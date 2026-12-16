# Secure Coding and Review Standards

This document adopts the repository's existing coding, review and lint rules as the project's
approved secure development standards, states which areas they cover, and records the reviews
that show them applied in the high-impact component classes of the
[impact classification](https://github.com/constructorfabric/gears-rust/issues/6551). The rules
themselves stay where they are; each section links the document that remains authoritative for
it, in the sense of [docs/toolkit-pr-review/README.md](../toolkit-pr-review/README.md): the
linked definition is the one that applies.

## Scope: what the standards cover

- **Who they bind** — every change that lands on `main`: code, tests, docs, workflows and
  release configuration, per [CONTRIBUTING.md](../../CONTRIBUTING.md) and the DCO rule
  ([§2.7 Sign Your Commits](../../CONTRIBUTING.md#27-sign-your-commits-dco)).
- **What they govern** — Rust implementation practice ([Rust coding standards](#rust-coding-standards)),
  how changes are reviewed ([Review rules](#review-rules)), the automated checks every change
  passes ([Automated checks](#automated-checks)), and how versions and releases are cut
  ([Release and provenance rules](#release-and-provenance-rules)).
- **Where they apply with extra force** — the high-impact component classes of
  [#6551](https://github.com/constructorfabric/gears-rust/issues/6551) (criterion (a)–(e) of its
  impact scale). [High-impact component classes](#high-impact-component-classes) lists their
  members; [Review records](#review-records) holds one dated record per class showing the rules
  applied to one release and one change in that class, with exceptions.

The standards' enforcement surface is the repository's own CI, and a change that does not pass
the checks that run for it does not land. On every pull request run the CRLF check
([crlf-check.yml](../../.github/workflows/crlf-check.yml)), the markdown-links check
([docs.yml](../../.github/workflows/docs.yml)) and the DCO check. The others run when their
trigger and path filter match: [ci.yml](../../.github/workflows/ci.yml) does not run at all for
changes that touch only `**/*.md` or `docs/**` (its `paths-ignore`) — the Architecture Lints job
has no path gate of its own and runs whenever ci.yml runs — and inside it, the `changes` job
gates the Clippy job (which also carries the crypto-facade check) and the Repo checks job on
Rust or CI-configuration changes, and the Security (cargo-deny) job on manifest, lockfile,
`deny.toml` or CI-configuration changes ([E4](#exceptions)). CodeQL
([codeql.yml](../../.github/workflows/codeql.yml)) skips draft PRs and picks its scan from the
changed files: a full Rust scan when non-test `.rs` sources change, a Python/Actions stub scan
when Python or workflow files change, no scan otherwise; its scheduled runs analyze everything.
`cargo fmt` ([fmt.yml](../../.github/workflows/fmt.yml)), the forbidden-words scan
([forbidden-words.yml](../../.github/workflows/forbidden-words.yml)) and ClusterFuzzLite
([clusterfuzzlite.yml](../../.github/workflows/clusterfuzzlite.yml)) run on pull requests whose
changed paths match their filters. Those three, like the CRLF and markdown-links checks, have no
push trigger: pushes to `main` are covered by the CI workflow under the same `paths-ignore` and
by the scheduled runs.

## Rust coding standards

| Area | Standard | Where it lives |
|---|---|---|
| Language and stack practice | Backend stack, data types, error handling (Problem Details), OpenAPI annotations | `guidelines/DNA/languages/RUST.md` (the `guidelines/DNA` submodule), indexed by [guidelines/README.md](../../guidelines/README.md) |
| Security practices for inputs, secrets, crypto use | Input validation, secrets management, dependency and crypto guidance | [guidelines/SECURITY.md](../../guidelines/SECURITY.md), [guidelines/DEPENDENCIES.md](../../guidelines/DEPENDENCIES.md) |
| Platform security behavior the code must follow | Language safety, secure ORM tenant scoping, authn/authz chain, credential storage, OAGW egress, FIPS crypto stack | [SECURITY.md §1–§5, §9](./SECURITY.md#1-rust-language-safety) |
| `unsafe` code | Forbidden in every crate that inherits the workspace lint profile: `unsafe_code = "forbid"` in the profile ([Cargo.toml L240–L247](../../Cargo.toml#L240-L247)); the crates that do not inherit the profile ([E1](#exceptions), [E3](#exceptions)) or that allow `unsafe` ([E2](#exceptions)) are recorded in [Exceptions](#exceptions) | [Cargo.toml](../../Cargo.toml) |
| Logging and output | No print/debug macros in production code (dylint `DE1301 no_print_macros`) | [SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints) |
| Direct SQL bypasses | Direct SeaORM execution methods disallowed; the `SecureSelect`/`SecureUpdateMany`/`SecureDeleteMany` wrappers are the query path | [clippy.toml](../../clippy.toml) (`disallowed-methods`), [SECURITY.md §2](./SECURITY.md#2-compile-time-tenant-scoping-secure-orm) |

## Review rules

| Area | Standard | Where it lives |
|---|---|---|
| Review process | Automated checks pass, at least one maintainer approval, all conversations resolved, branch up to date with `main` | [CONTRIBUTING.md §2.10](../../CONTRIBUTING.md#210-review-process) |
| The rule set a review applies | Named rules across six modules (security, toolkit, errors, async, design, tests) plus the architecture pass, each with a severity; the modules under `docs/toolkit-pr-review/rules/` are the authoritative definitions, and `RULES.md` is the generated index kept in agreement with them and with `Cargo.toml` by `tools/scripts/toolkit-pr-review/lint.py`, which the CI `Repo checks` job runs | [docs/toolkit-pr-review/RULES.md](../toolkit-pr-review/RULES.md), [review-conventions.md](../toolkit-pr-review/review-conventions.md) |
| Security review criteria | `RUST-SEC-001` (boundary validation), `RUST-SEC-002` (response headers), `TOOLKIT-SEC-001/002` (SecureConn, PolicyEnforcer), `RUST-NO-006` (no `unsafe` without tight justification), `RUST-DEP-001` (dependency hygiene) and the rest of the CRITICAL/HIGH security rules | [docs/toolkit-pr-review/RULES.md](../toolkit-pr-review/RULES.md) |
| Design review | Architecture, data flows and public contracts of a PR or design artifact, with evidence-only findings | [guidelines/DESIGN_REVIEW.md](../../guidelines/DESIGN_REVIEW.md) |
| Automated reviewers | CodeRabbit on every PR; Graphite and Claude Code on manual trigger | [SECURITY.md §12](./SECURITY.md#12-pr-review-bots) |
| PR description | The repository PR template (description, type of change, testing, checklist) | [.github/pull_request_template.md](../../.github/pull_request_template.md) |

## Automated checks

| Check | What it enforces | Where it runs |
|---|---|---|
| Workspace lint profile | `unsafe_code = "forbid"`; clippy with the full `pedantic` group at `deny` plus named `deny` rules (`unwrap_used`, `expect_used`, `await_holding_lock`, cast and float rules, …) and one `allow` (103 named `deny` entries at the 2026-12-16 review records, head `22b9f3659`; the linked table is the source and the count is re-run by the command in [Sources](#sources)); thresholds in `clippy.toml` (cognitive complexity 20, stack size 512 KB, max 2 boolean struct fields); `allow-unwrap-in-tests` / `allow-expect-in-tests` scope the panic-call bans to non-test code | [Cargo.toml L240–L247](../../Cargo.toml#L240-L247) and the `[workspace.lints.clippy]` table, [clippy.toml](../../clippy.toml) |
| Who carries the profile | Every workspace crate that opts in with `[lints] workspace = true`. As of the 2026-12-16 review records (head `22b9f3659`) 174 of 185 tracked crate manifests inherit it; the 11 that do not are listed in [Exceptions](#exceptions), and each review record states the lint-profile coverage of the release it reviews | Reproduce: `git ls-files '*Cargo.toml' \| grep -cv '^Cargo.toml$'` → 185; `git ls-files '*Cargo.toml' \| grep -v '^Cargo.toml$' \| xargs grep -A1 '^\[lints\]$' \| grep -c 'workspace = true'` → 174 |
| Clippy | `cargo clippy --workspace --all-targets --all-features -- -D warnings -D clippy::perf` (`make clippy`); a nightly job runs the full feature matrix | [gears-rust.mk](../../gears-rust.mk) via [.gears-dna/gears.mk](../../.gears-dna/gears.mk), CI job [ci.yml L281–L282](../../.github/workflows/ci.yml#L281-L282), [clippy-nightly.yml](../../.github/workflows/clippy-nightly.yml) |
| Architecture lints | Dylint rules orchestrated by `cargo-gears` (DE0706 `no_direct_sqlx`, DE0707 `drop_zeroize`, DE0708 `no_non_fips_hasher`, DE1301 `no_print_macros`, layer and API rules); the currently skipped rules and their reasons are in the manifest | [SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints), [Gears.toml](../../Gears.toml), [dylint.toml](../../dylint.toml) |
| Formatting and hygiene | `cargo fmt --check`; CRLF check; forbidden-words scan of added lines | [fmt.yml](../../.github/workflows/fmt.yml), [crlf-check.yml](../../.github/workflows/crlf-check.yml), [forbidden-words.yml](../../.github/workflows/forbidden-words.yml) |
| Dependency policy | `cargo deny check`: RustSec advisories are hard errors, license allow-list, crates.io-only sources. Runs in the CI `Security` job when a PR touches manifests, lockfiles or `deny.toml` — the path filter is recorded in [Exceptions](#exceptions) | [deny.toml](../../deny.toml), [SECURITY.md §8](./SECURITY.md#8-dependency-security--cargo-deny) |
| Static analysis | CodeQL on Actions, Python and Rust on PRs and on schedule | [codeql.yml](../../.github/workflows/codeql.yml) |
| Crypto facade | Application code may not reach TLS/crypto primitives except through the facade (`tools/scripts/check_crypto_facade.py`) | [ci.yml L274–L279](../../.github/workflows/ci.yml#L274-L279) |
| Documentation links | Offline lychee link check over tracked markdown, submodule included | [Makefile `lychee` target](../../gears-rust.mk), [docs.yml](../../.github/workflows/docs.yml) |
| Repository rules | Gear naming, PR-review rule set agreement, packaging metadata, release configuration, test-container pins | [ci.yml `Repo checks` job](../../.github/workflows/ci.yml) |
| Local hooks | The same checks scoped to changed files, as pre-commit/pre-push hooks | [CONTRIBUTING.md §2.6.1](../../CONTRIBUTING.md#261-git-hooks) |
| Fuzzing | ClusterFuzzLite on PRs (10 min/target, address sanitizer) and extended runs on `main` | [SECURITY.md §10](./SECURITY.md#10-continuous-fuzzing), [clusterfuzzlite.yml](../../.github/workflows/clusterfuzzlite.yml) |

## Release and provenance rules

- **DCO 1.1** — every commit carries a `Signed-off-by` line
  ([CONTRIBUTING.md §2.7](../../CONTRIBUTING.md#27-sign-your-commits-dco)); a `DCO` check runs on
  pull requests, and docs-only commits are signed automatically by
  [dco-signoff.yml](../../.github/workflows/dco-signoff.yml).
- **Versioning** — SemVer per crate with the pre-1.0 rule that a `0.x` minor bump is the breaking
  release ([RELEASING.md, Versioning policy](../RELEASING.md#versioning-policy-as-implemented)).
- **Releasing** — release-plz bumps versions, updates the root changelog, publishes to crates.io
  and creates per-crate tags (`<crate>-v<version>`) and GitHub Releases; what gets published and
  what gets a changelog or Release page is defined per path
  ([RELEASING.md, What gets published](../RELEASING.md#what-gets-published),
  [What gets a changelog and a GitHub Release](../RELEASING.md#what-gets-a-changelog-and-a-github-release)).
  Release configuration is checked in CI (`make check-release-config`).

## High-impact component classes

The impact classification of
[#6551](https://github.com/constructorfabric/gears-rust/issues/6551) defines when a shipped
component is High: it makes or enforces access, identity, tenancy, admission or policy decisions
((a)); stores or transmits credentials, secrets or keys ((b)); terminates or initiates transport
across a trust boundary ((c)); moves money or entitlements ((d)); or implements the platform's
data-isolation mechanics ((e)). That classification is being adopted in parallel by
[PR #6626](https://github.com/constructorfabric/gears-rust/pull/6626) and is **not yet on
`main`** at the 2026-12-16 review records; this page builds on its scale and restates the
mapping here — with every component's role linked to the document that states it
([SECURITY.md](./SECURITY.md)) — so the classes stand on their own. The table maps every
component classified High to its class or classes, so the [review records](#review-records)
below answer for all of them; when #6626 lands, this page follows it the way it follows every
linked source.

| Class | Criterion | High components |
|---|---|---|
| Access, identity, tenancy, admission and policy decisions | (a) | Flight Control, API Gateway, Account Management, AuthN Resolver, AuthN plugins (static, Firebase), OIDC AuthN plugin, AuthZ Resolver, Tenant Resolver, Policy Engine, Admission Control, Resource Group, gRPC Hub, License Resolver, License Enforcement, Toolkit Security, Toolkit Auth, Toolkit HTTP middleware, Toolkit K8s auth, Toolkit GTS, Toolkit policy evaluation |
| Credentials, secrets and keys | (b) | Account Management, Credstore, OAGW, GitHub Mirror |
| Transport across trust boundaries and cryptography | (c) | Flight Control, API Gateway, AuthN Resolver, AuthN plugins (static, Firebase), OIDC AuthN plugin, OAGW, GitHub Mirror (`gears/github-mirror`), Toolkit Security, Toolkit HTTP middleware, Toolkit HTTP proxy, rustls corecrypto provider, rustls FIPS shim, Profile 2 (Self-Hosted), Profile 3 (K8s Native), Toolkit-platform chart, FIPS build |
| Money and entitlements | (d) | BSS money (`gears/bss/libs/money`), BSS ledger (`gears/bss/ledger`), BSS pricing (`gears/bss/pricing`), BSS rate provider (`gears/bss/rate-provider`), BSS orders (`gears/bss/orders`), BSS approvals (`gears/bss/approvals`) |
| Tenant data-isolation mechanics | (e) | Toolkit DB, Toolkit GTS, AuthZ Resolver, Tenant Resolver |

Components carrying several criteria appear in each class that applies (for example the AuthZ
Resolver is in the (a) and (e) classes). The deployment profiles of class (c) are covered by the
records of the components that implement their boundary behavior; they have no releases of their
own.

## Review records

Each record below is a dated review of **one release and one change** in its class against the
standards above, made by the document owner on 2026-12-16 at the repository head `22b9f3659`.
Method, identical for every record:

- **Release review** — the component's most recent release pair (`git diff <tag-1>..<tag> --
  <component path>`), checked for the release rules of
  [Release and provenance rules](#release-and-provenance-rules) and scanned for the coding
  standards' banned patterns (`unwrap()`, `expect(`, `unsafe`, print/debug macros) in added
  lines, with test code separated (`allow-unwrap-in-tests`).
- **Change review** — the most recent security-relevant merged PR in the class, checked for the
  [review rules](#review-rules) (approvals, review cycle, automated checks at the PR head, DCO on
  every commit, PR description) and scanned like the release.
- **Security rules** — both reviews are additionally read against the named security rules of
  [The rule set a review applies](#review-rules) — `RUST-SEC-001` (boundary validation),
  `RUST-SEC-002` (response headers), `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` (SecureConn,
  PolicyEnforcer), `RUST-NO-006` (`unsafe` justification), `RUST-DEP-001` (manifest hygiene) —
  and the record states each rule's outcome, including the rules the reviewed delta does not
  trigger (recorded as not applicable, with what the delta touches instead).

### Record: access, identity, tenancy, admission and policy decisions — 2026-12-16

**Release reviewed: [`cf-gears-authz-resolver-v0.6.1`](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-authz-resolver-v0.6.1)** (delta `v0.6.0..v0.6.1`, 12 files, +106/−88 in `gears/system/authz-resolver`).

| Rule | Observation | Result |
|---|---|---|
| Automated release | Tag created by `github-actions[bot]`; published to [docs.rs 0.6.1](https://docs.rs/cf-gears-authz-resolver/0.6.1); [GitHub Release](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-authz-resolver-v0.6.1) published 2026-12-09; changelog entry with compare link at [CHANGELOG.md L1004](../../CHANGELOG.md#L1004) | pass |
| Versioning | `0.6.1` is a patch bump over `0.6.0`; the breaking batch-evaluation change of [PR #6152](https://github.com/constructorfabric/gears-rust/pull/6152) (`feat!`) was released as the `0.x` minor `0.6.0` | pass |
| Coding standards scan | No `unwrap()`, `expect(`, `unsafe` or print/debug macros in the delta's added lines | pass |
| Lint profile | The authz-resolver, its SDK and its plugins carry `[lints] workspace = true` | pass |
| Security rules | `RUST-SEC-001` not triggered — the added lines are `PartialEq`/`Eq` derives on the existing serialized constraint models and test assertions, no input boundary ([constraints.rs](../../gears/system/authz-resolver/authz-resolver-sdk/src/constraints.rs)); `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` not applicable — no database access or policy call in the delta; `RUST-NO-006` pass — no `unsafe`, the crates inherit the profile's `forbid`; `RUST-DEP-001` not triggered — the manifest changes are version fields of workspace path dependencies, no new source, registry or unbounded range | pass |

**Change reviewed: [PR #6152](https://github.com/constructorfabric/gears-rust/pull/6152) — feat(authz-resolver)!: implement batch evaluation** (merged 2026-12-01; 194 files, +7607/−459).

| Rule | Observation | Result |
|---|---|---|
| PR description | Names the component and the API it adds, links the design record ([ADR-0006](../arch/authorization/ADR/0006-batch-access-evaluation.md), [DESIGN.md — Batch Evaluation](../arch/authorization/DESIGN.md)), marks the breaking change | pass |
| Approval by the owner | Approved by @aviator5 — the CODEOWNERS owner of `/gears/system/authz-resolver` ([.github/CODEOWNERS](../../.github/CODEOWNERS)) — plus three more approvals; review comments from @fluiderson, @aviator5, @nonameffh | pass |
| Automated checks at the PR head | Clippy, Architecture Lints, cargo fmt, CodeQL, cargo-deny, Check Markdown Links, CRLF, Repo checks, API contract checks — all success | pass |
| DCO | `Signed-off-by` on the PR's only commit; the CI DCO check's per-commit table passed at the head ([check runs](https://github.com/constructorfabric/gears-rust/commit/61e11794e12bf6ea696fb6f29fb40851da29364c/checks)) | pass |
| Coding standards scan | Added `unwrap()`/`expect(` lines sit only in `#[cfg(test)]` modules (e.g. the tests module of `authz-resolver/src/gear.rs`); the one flagged pattern in production code is the `#[expect(clippy::trivially_copy_pass_by_ref, …)]` lint expectation on the batch-options accessor in `authz-resolver-sdk/src/batch.rs`, with its reason recorded inline ("serde `skip_serializing_if` passes a reference") — a suppression under `RUST-LINT-001` hygiene, not an `expect()` call | pass |
| Security rules | `RUST-SEC-001` pass — the batch API validates at the boundary: a hard item cap whose decoding stops past it (`MAX_BATCH_ITEMS` in [batch.rs](../../gears/system/authz-resolver/authz-resolver-sdk/src/batch.rs)), a per-route body limit from the gear's config (`RestRouteOptions::body_limit` in [gear.rs](../../gears/system/authz-resolver/authz-resolver/src/gear.rs)), the gear config validated at init, typed serde models with schema bounds, and batch concurrency capped by the plugin's `BatchConcurrencyConfig`; `TOOLKIT-SEC-002` pass — the new `PolicyEnforcer` batch methods compile each returned result with the same validation as the single-check path (`require_constraints`, supported properties, negotiated capabilities), so batching cannot widen what the PEP applies ([the rule's definition](../toolkit-pr-review/rules/toolkit.md)); `RUST-SEC-002` not applicable — the routes register through the resolver's existing REST bootstrap, no new server bootstrap or response middleware; `TOOLKIT-SEC-001` not applicable — no database access in the delta; `RUST-NO-006` pass — no `unsafe` in the added lines; `RUST-DEP-001` not triggered — the manifest changes add workspace-path dependency features and dev-dependencies, no new source, registry or unbounded range, and the lockfile gains no new `source` entry | pass |

**Exceptions:** none in this record.

### Record: credentials, secrets and keys — 2026-12-16

**Release reviewed: [`cf-gears-credstore-v0.9.1`](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-credstore-v0.9.1)** (delta `v0.9.0..v0.9.1`, 5 files, +16/−18 in `gears/credstore`).

| Rule | Observation | Result |
|---|---|---|
| Automated release | Tag by `github-actions[bot]`; [docs.rs 0.9.1](https://docs.rs/cf-gears-credstore/0.9.1); [GitHub Release](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-credstore-v0.9.1) published 2026-12-09; changelog entry at [CHANGELOG.md L936](../../CHANGELOG.md#L936) | pass |
| Versioning | Patch bump (`0.9.0` → `0.9.1`) | pass |
| Coding standards scan | No banned patterns in the delta's added lines | pass |
| Lint profile | The credstore crates and plugins carry `[lints] workspace = true` | pass |
| Security rules | `RUST-SEC-001` not triggered — the added lines are `PartialEq`/`Eq` derives on the existing secret model and test assertions, no input boundary ([model.rs](../../gears/credstore/v2/credstore/src/domain/secret/model.rs)); `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` not applicable — no database access or policy call in the delta; `RUST-NO-006` pass — no `unsafe`, the crates inherit the profile's `forbid`; `RUST-DEP-001` not triggered — the manifest changes are version fields of workspace path dependencies, no new source, registry or unbounded range | pass |

**Change reviewed: [PR #6444](https://github.com/constructorfabric/gears-rust/pull/6444) — fix(github-mirror): resume a sync with the scope it was started with** (merged 2026-12-15; 11 files, +279/−9).

| Rule | Observation | Result |
|---|---|---|
| PR description | Names the component, the credential-scope defect it fixes and the measurements before/after | pass |
| Review cycle | @MikeFalcon77 requested changes; the PR was reworked and then approved by @MikeFalcon77, @Artifizer and @ainetx; CodeRabbit reviewed as the automated pass | pass |
| Automated checks at the PR head | Clippy, Architecture Lints, cargo fmt, CodeQL, cargo-deny, Check Markdown Links, CRLF, Repo checks, API contract checks — all success | pass |
| DCO | `Signed-off-by` on every commit of the PR except its merge commit, which the DCO check exempts (4 of 5 commits); the CI DCO check's per-commit table passed at the head ([check runs](https://github.com/constructorfabric/gears-rust/commit/3c789228071054497177a558d9ab0ef1f2cbb31a/checks)) | pass |
| Coding standards scan | Added `expect(`/`unwrap()` lines sit only under `tests/` (`sync_scope_resume_test.rs`, `migrations_test.rs`) | pass |
| Security rules | `RUST-SEC-001` pass — the delta's credential handling: the stored fields carry the credential-**store key**, not the credential ([entity.rs](../../gears/github-mirror/github-mirror/src/infra/storage/entity.rs), [sea_orm_repo.rs](../../gears/github-mirror/github-mirror/src/infra/storage/sea_orm_repo.rs)); the sync scope round-trips as typed serde JSON, an unreadable stored scope falls back to the configured scope with a warning that names the repository and the parse error, not the scope ([sea_orm_repo.rs](../../gears/github-mirror/github-mirror/src/infra/storage/sea_orm_repo.rs), `readable_sync_scope`); no added log line carries credential material; the delta's only raw SQL is the migration's own DDL with constant identifiers ([m0005_sync_scope.rs](../../gears/github-mirror/github-mirror/src/infra/storage/migrations/m0005_sync_scope.rs)); `TOOLKIT-SEC-001` pass in the repository query path — the delta's query changes keep the wrappers, and the migration obtains its own connection only for that DDL; `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `TOOLKIT-SEC-002` not applicable — no protected-resource access outside the existing authorization path; `RUST-NO-006` pass — no `unsafe` in the added lines; `RUST-DEP-001` not applicable — the delta touches no manifest | pass |

**Exceptions:** none in this record.

### Record: transport across trust boundaries and cryptography — 2026-12-16

**Release reviewed: [`cf-gears-oagw-v0.10.2`](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-oagw-v0.10.2)** (delta `v0.10.1..v0.10.2`, 7 files, +24/−23 in `gears/system/oagw`).

| Rule | Observation | Result |
|---|---|---|
| Automated release | Tag by `github-actions[bot]`; [docs.rs 0.10.2](https://docs.rs/cf-gears-oagw/0.10.2); [GitHub Release](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-oagw-v0.10.2) published 2026-12-09; changelog entry at [CHANGELOG.md L920](../../CHANGELOG.md#L920) | pass |
| Versioning | Patch bump (`0.10.1` → `0.10.2`); the breaking streaming change of [PR #6131](https://github.com/constructorfabric/gears-rust/pull/6131) (`feat!`) was released as the `0.x` minor `0.10.0` line | pass |
| Coding standards scan | No banned patterns in the delta's added lines | pass |
| Lint profile | The `oagw` and `oagw-sdk` manifests carry no `[lints]` section, so the workspace clippy profile does not apply to these two crates — recorded as [exception E1](#exceptions) | **exception noted** |
| Security rules | `RUST-SEC-001` not triggered — the added lines are `PartialEq` derives on the existing error types and test changes, no input boundary; `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` not applicable — no database access or policy call in the delta; `RUST-NO-006` pass — no `unsafe` in the added lines; `RUST-DEP-001` not triggered — the manifest changes are version fields of workspace path dependencies, no new source, registry or unbounded range | pass |

**Change reviewed: [PR #6131](https://github.com/constructorfabric/gears-rust/pull/6131) — feat(oagw)!: stream REST request bodies with exact Content-Length** (merged 2026-12-02; 41 files, +3476/−415).

| Rule | Observation | Result |
|---|---|---|
| PR description | Names the component, the memory and signed-request defects it fixes, marks the breaking change | pass |
| Approval | Approved by @ainetx and @Artifizer after review comments from @MikeFalcon77 and CodeRabbit | pass |
| Automated checks at the PR head | Clippy, Architecture Lints, cargo fmt, CodeQL, Check Markdown Links, CRLF, Repo checks, API contract checks — success; `Security (cargo-deny)` was **skipped by its path filter** (no manifest, lockfile or `deny.toml` change in the PR) — recorded as [exception E4](#exceptions) | pass, one check skipped |
| DCO | `Signed-off-by` on every commit of the PR (2 commits, the merge commit included); the CI DCO check's per-commit table passed at the head ([check runs](https://github.com/constructorfabric/gears-rust/commit/436f49f5d5894880fb07eead2a3859fb060679ce/checks)) | pass |
| Coding standards scan | Added `unwrap()`/`expect(` lines sit only in `#[cfg(test)]` modules (`service.rs` tests module, `body.rs` tests module) and test files | pass |
| Security rules | `RUST-SEC-001` pass — the streamed request body is bounded at the gateway: the stream is size-limited and length-checked against its declared `Content-Length` (`limit_body_stream`, `StreamedBodyState` in [request_body.rs](../../gears/system/oagw/oagw/src/infra/proxy/request_body.rs)), a declared length over `max_body_size` is rejected before the body is read and an over-long stream is cut with `413`, and a length mismatch fails the request with `400 INVALID_CONTENT_LENGTH`; `RUST-SEC-002` not applicable — the delta changes no router, server bootstrap or response middleware; `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` not applicable — no database access or policy call in the delta; `RUST-NO-006` pass — no `unsafe` in the added lines; `RUST-DEP-001` not applicable — the delta touches no manifest | pass |

**Exceptions:** [E1](#exceptions) (lint profile), [E4](#exceptions) (cargo-deny path filter).

### Record: money and entitlements — 2026-12-16

**Release reviewed: [`cf-gears-bss-money-v0.2.1`](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-bss-money-v0.2.1)** (delta `v0.2.0..v0.2.1`, 6 files, +541/−31 in `gears/bss/libs/money`).

| Rule | Observation | Result |
|---|---|---|
| Automated release | Tag by `github-actions[bot]`; [docs.rs 0.2.1](https://docs.rs/cf-gears-bss-money/0.2.1); [GitHub Release](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-bss-money-v0.2.1) published 2026-10-31; changelog entry at [CHANGELOG.md L8216](../../CHANGELOG.md#L8216) | pass |
| Versioning | Patch bump (`0.2.0` → `0.2.1`) | pass |
| Coding standards scan | Added `unwrap()` lines sit only in `src/exact_tests.rs` (test file); no banned patterns in production code | pass |
| Lint profile | The money crate carries `[lints] workspace = true` | pass |
| Security rules | `RUST-SEC-001` pass — the release's added decimal parsers enforce explicit limits before processing: a byte cap on the input text and digit caps on integer and fraction parts, out-of-range amounts rejected ([exact.rs](../../gears/bss/libs/money/src/exact.rs), `parse_decimal`, `DECIMAL_TEXT_BYTES`/`DECIMAL_INTEGER_DIGITS`/`DECIMAL_FRACTION_DIGITS`); `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` not applicable — no database access or policy call in the delta; `RUST-NO-006` pass — no `unsafe`, the crate inherits the profile's `forbid`; `RUST-DEP-001` not triggered — the manifest change is the crate's own version field | pass |

The other class members (`gears/bss/ledger`, `gears/bss/pricing`, `gears/bss/orders`,
`gears/bss/approvals`) are not version-published: their
manifests carry no `version` field, so release-plz does not tag them — the documented publishing
rule ([RELEASING.md, What gets published](../RELEASING.md#what-gets-published), "gears/bss/**
relies on this today"). Their standard is checked by the change review below and by the same CI
gate set as every other crate.

**Change reviewed: [PR #6418](https://github.com/constructorfabric/gears-rust/pull/6418) — feat(pricing): freeze the plan's code, name and revision number in the acceptance receipt** (merged 2026-12-14; 18 files, +466/−23).

| Rule | Observation | Result |
|---|---|---|
| PR description | Names the component and the contract change, links the decision record it implements | pass |
| Approval | Approved by @entropyshift and @ainetx; @diffora — the CODEOWNERS owner of `/gears/bss/` — reviewed and commented; CodeRabbit reviewed | pass |
| Automated checks at the PR head | Clippy, Architecture Lints, cargo fmt, CodeQL, Check Markdown Links, CRLF, Repo checks, API contract checks — success; `Security (cargo-deny)` skipped by its path filter ([E4](#exceptions)) | pass, one check skipped |
| DCO | `Signed-off-by: Diffora` on every commit of the PR (2 commits); the CI DCO check's per-commit table passed at the head ([check runs](https://github.com/constructorfabric/gears-rust/commit/a480ce21367603a7b37fd27d8d297711e1b74f71/checks)) | pass |
| Coding standards scan | The flagged patterns in production code are `#[expect(...)]` lint-expectation attributes in `orders-sdk/src/commercial/wire.rs` (a suppression under `RUST-LINT-001` hygiene, not an `expect()` call); `unwrap()` lines otherwise only under `tests/` | pass |
| Security rules | `RUST-SEC-001` pass — the receipt's wire form is deserialized by typed serde models, and the added integer deserializer rejects non-canonical spellings instead of accepting them ([wire.rs](../../gears/bss/orders/orders-sdk/src/commercial/wire.rs), `noncanonical integer`); `TOOLKIT-SEC-001` pass — the added receipt tests reach the database through the repository's `acceptance_repo` wrappers with a tenant-scoped `AccessScope` ([postgres_commercial_receipts.rs](../../gears/bss/pricing/pricing/tests/postgres_commercial_receipts.rs)), and the delta changes no production database access; `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `TOOLKIT-SEC-002` not applicable — no policy call in the delta; `RUST-NO-006` pass — no `unsafe` in the added lines; `RUST-DEP-001` not applicable — the delta touches no manifest | pass |

**Exceptions:** [E4](#exceptions) (cargo-deny path filter).

### Record: tenant data-isolation mechanics — 2026-12-16

**Release reviewed: tag [`cf-gears-toolkit-db-v0.19.2`](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-toolkit-db-v0.19.2)** (delta `v0.19.1..v0.19.2`, 6 files, +57/−9 in `libs/toolkit-db`).

| Rule | Observation | Result |
|---|---|---|
| Automated release | Tag by `github-actions[bot]`; published to [docs.rs 0.19.2](https://docs.rs/cf-gears-toolkit-db/0.19.2). As a `libs/**` crate it is folded into the single `cf-gears-toolkit` release: no changelog section of its own and no GitHub Release page — the documented rule ([RELEASING.md](../RELEASING.md#what-gets-a-changelog-and-a-github-release), implemented at [release-plz.toml L118–L121](../../release-plz.toml#L118-L121)); the per-crate tag is the release record | pass, per the libs/** rule |
| Versioning | Patch bump (`0.19.1` → `0.19.2`) | pass |
| Coding standards scan | The added `unwrap()`/`expect(` lines sit only in `src/outbox/integration_tests.rs` (test file) | pass |
| Lint profile | The toolkit-db and toolkit-db-macros manifests carry `[lints] workspace = true` | pass |
| Security rules | `RUST-SEC-001` not triggered — the added lines are `PartialEq`/`Eq` derives on existing types, a reconciler pass counter and test changes, no input boundary ([manager.rs](../../libs/toolkit-db/src/outbox/manager.rs)); `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` not applicable — the delta changes no database access path; `RUST-NO-006` pass — no `unsafe`, the crates inherit the profile's `forbid`; `RUST-DEP-001` not triggered — the manifest change is the crate's own version field | pass |

**Change reviewed: [PR #4746](https://github.com/constructorfabric/gears-rust/pull/4746) — refactor(secure-orm)!: one SCOPE_PROPERTIES table instead of two methods that must agree** (merged 2026-11-12; 56 files, +868/−1464).

| Rule | Observation | Result |
|---|---|---|
| PR description | Names the component, the invariant it restores (property-to-column mapping described once instead of twice by hand), links the issue and the rework after review | pass |
| Approval by the owner | @MikeFalcon77 — the CODEOWNERS owner of `/libs/` — requested changes on 2026-11-09; the PR was reworked and approved by @MikeFalcon77 at 2026-11-12T18:52:59Z, 12 seconds before the 18:53:11Z merge; further review comments from @vasylcf and @ainetx | pass |
| Automated checks at the PR head | Clippy, Architecture Lints, cargo fmt, CodeQL, Check Markdown Links, CRLF, Repo checks, API contract checks — success; `Security (cargo-deny)` skipped by its path filter ([E4](#exceptions)) | pass, one check skipped |
| DCO | `Signed-off-by` on every commit of the PR (29 commits, its five merge commits included); the CI DCO check's per-commit table passed at the head ([check runs](https://github.com/constructorfabric/gears-rust/commit/d830b1fc5e260239559fe30451afd07c8841454e/checks)) | pass |
| Coding standards scan | No `unwrap()`, `expect(`, `unsafe` or print/debug macros anywhere in the added lines | pass |
| Security rules | `RUST-SEC-001` pass — the change is the tenant data-isolation mechanic itself: an entity's scope is declared once as `ScopableEntity::SCOPE` with a field per dimension, `resolve_property` maps PEP property names onto declared columns, and an invalid, repeated or unrestricted-with-property declaration is rejected at compile time (the derive and its compile-time checks in [toolkit-db-macros/src/scopable.rs](../../libs/toolkit-db-macros/src/scopable.rs) and the PR's fix commits, [PR #4746](https://github.com/constructorfabric/gears-rust/pull/4746)); `TOOLKIT-SEC-001` pass — the scoping stays inside `SecureConn`'s query build, no direct connection or raw query in the delta; `TOOLKIT-SEC-002` not applicable to this delta — it changes the ORM's scope declaration and `SecureConn`'s query build, and no `PolicyEnforcer` call site is in the delta, so the rule's provenance (an `AccessScope` obtained from the enforcer) is neither exercised nor weakened here; `RUST-SEC-002` not applicable — no router, server bootstrap or response middleware in the delta; `RUST-NO-006` pass — no `unsafe` in the added lines; `RUST-DEP-001` not applicable — the delta touches no manifest | pass |

**Exceptions:** [E4](#exceptions) (cargo-deny path filter).

## Exceptions

| ID | Scope | Exception | Reason and source |
|---|---|---|---|
| E1 | `gears/system/oagw` (`oagw`, `oagw-sdk`) | The two crate manifests carry no `[lints]` section, so the workspace lint profile — including `unsafe_code = "forbid"` at profile level and the clippy `pedantic`/deny set — is not applied to them; they are still compiled under CI's `-D warnings` and pass `make clippy` | Manifests at [gears/system/oagw/oagw/Cargo.toml](../../gears/system/oagw/oagw/Cargo.toml) and [oagw-sdk/Cargo.toml](../../gears/system/oagw/oagw-sdk/Cargo.toml) carry no lint table (reproduce: `grep -c lints <manifest>` → 0) |
| E2 | `libs/rustls-corecrypto-provider` | Opts out of lint inheritance with its own `[lints.rust]` table: `unsafe_code = "allow"` while re-stating the rest of the workspace `rust` set; it does not inherit the workspace clippy table | [libs/rustls-corecrypto-provider/Cargo.toml L18–L28](../../libs/rustls-corecrypto-provider/Cargo.toml#L18-L28): "thin FFI wrapper over CommonCrypto; it inherently needs `unsafe`" |
| E3 | Example, fixture and tool crates | Example and trybuild-fixture crates and the workspace tools declare minimal own lint tables or none: `examples/oop-gears/calculator/calculator`, `examples/oop-gears/calculator/calculator-sdk`, `examples/oop-gears/calculator-gateway/calculator-gateway(-sdk)`, `gears/system/event-broker/event-broker-sdk` (`[lints.rust] unexpected_cfgs` for trybuild), `tools/fuzz`, `tools/gts-analyze`, `tools/xtask` (workspace tools, `publish = false`) | The manifests themselves; the crate count in [Automated checks](#automated-checks) |
| E4 | CI `Security (cargo-deny)` job | Skipped by its path filter on PRs that touch no manifests, lockfiles or `deny.toml` — it was skipped on 3 of the 5 change reviews above (#6131, #6418, #4746) and ran on the other 2 | [ci.yml](../../.github/workflows/ci.yml) path filter; the check-run conclusions cited in the records |
| E5 | Test code | `clippy.toml` sets `allow-unwrap-in-tests` and `allow-expect-in-tests`: `unwrap()`/`expect()` are banned in production code, allowed in tests; the records above separate the two | [clippy.toml](../../clippy.toml) |
| E6 | Dylint skips | Four architecture rules are skipped workspace-wide with written reasons (tool-path false positives and pending migrations): `de0504_client_versioning`, `de1101_tests_in_separate_files`, `de0101_no_serde_in_contract`, `de0102_no_toschema_in_contract` | [Gears.toml](../../Gears.toml) `skip` list with per-entry comments |

An exception to these standards is added to this table by the change that introduces it, with
its reason and source, the way the lint-profile table is kept true by the changes that touch it.

## Keeping the standards in use

- **Review records accrue here.** Each new record reviews one release and one change in every
  high-impact class and is appended to [Review records](#review-records) with its date and the
  repository head it was made at; at least one full round of records per quarter, and a new
  record for a class whenever a rule in [The standards](#rust-coding-standards) that binds it
  changes. The first round is the 2026-12-16 set above.
- **The standards stay authoritative at their sources.** When a linked document changes, this
  page follows it; a rule that loses its source is removed here in the same change.
- **Exceptions are registered, not silent.** [Exceptions](#exceptions) is part of every review
  record's vocabulary: a record either passes a rule or cites an exception by ID.

## Document control

| Field | Record |
|---|---|
| Document owner | @ainetx (assignee of [#6547](https://github.com/constructorfabric/gears-rust/issues/6547)) |
| First adopted | 2026-12-16 |
| Acknowledgement | The merge of the pull request that adds this document is the recorded acknowledgement; the five dated review records above are the dated records that put the standards in use from the first revision |
| Review cadence | See [Keeping the standards in use](#keeping-the-standards-in-use) |
| Frameworks | [OWASP SAMM 2.2, G-PC-A — Policy & Compliance, Policy and Standards stream A](https://owaspsamm.org/model/governance/policy-and-compliance/stream-a/), Level 1; [NIST SSDF 1.1, PW.5.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=22) ([CPRT](https://csrc.nist.gov/projects/cprt/catalog#/cprt/framework/version/SP_800_218_1_1_0/home?element=PW.5.1)), [PW.7.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23) ([CPRT](https://csrc.nist.gov/projects/cprt/catalog#/cprt/framework/version/SP_800_218_1_1_0/home?element=PW.7.1)) |

## Sources

- Standards and their authoritative documents:
  [guidelines/README.md](../../guidelines/README.md),
  `guidelines/DNA/languages/RUST.md` (the `guidelines/DNA` submodule),
  [guidelines/SECURITY.md](../../guidelines/SECURITY.md),
  [guidelines/DEPENDENCIES.md](../../guidelines/DEPENDENCIES.md),
  [guidelines/DESIGN_REVIEW.md](../../guidelines/DESIGN_REVIEW.md),
  [docs/security/SECURITY.md](./SECURITY.md),
  [CONTRIBUTING.md](../../CONTRIBUTING.md),
  [docs/toolkit-pr-review/](../toolkit-pr-review/README.md),
  [docs/RELEASING.md](../RELEASING.md).
- Enforcement configuration and workflows:
  [Cargo.toml](../../Cargo.toml) (`[workspace.lints]`), [clippy.toml](../../clippy.toml),
  [Gears.toml](../../Gears.toml), [dylint.toml](../../dylint.toml), [deny.toml](../../deny.toml),
  [release-plz.toml](../../release-plz.toml), [.github/CODEOWNERS](../../.github/CODEOWNERS),
  [.github/pull_request_template.md](../../.github/pull_request_template.md) and the workflows
  linked in [Automated checks](#automated-checks).
- Review records: the tags, changelog entries, crates.io pages, GitHub Releases, pull requests
  and check-run conclusions linked inline in
  [Review records](#review-records); the review commands of the
  [method](#review-records) were run at head `22b9f3659` on 2026-12-16.
- Counts: 185 tracked crate manifests and 174 inheriting the workspace lint profile, with the
  reproduction commands shown in [Automated checks](#automated-checks); 103 named clippy
  `deny` entries plus the `pedantic` group and one `allow`, with the reproduction command
  `sed -n '/\[workspace.lints.clippy\]/,/^\[/p' Cargo.toml \| grep -cE '^\s*[\w-]+\s*=\s*"deny'`.
- Classification source: [#6551](https://github.com/constructorfabric/gears-rust/issues/6551)
  (impact scale criteria (a)–(e)); this item: [#6547](https://github.com/constructorfabric/gears-rust/issues/6547).
