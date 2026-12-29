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
  how changes are reviewed ([Review rules](#review-rules)), the automated checks that run for
  a change ([Automated checks](#automated-checks)), and how versions and releases are cut
  ([Release and provenance rules](#release-and-provenance-rules)).
- **Where they apply with extra force** — the high-impact component classes of
  [#6551](https://github.com/constructorfabric/gears-rust/issues/6551) (criterion (a)–(e) of its
  impact scale). [High-impact component classes](#high-impact-component-classes) lists their
  members; [Review records](#review-records) holds one dated record per class showing the rules
  applied to one release and one change in that class, with exceptions.

The standards' enforcement surface is the repository's own CI and the review of each pull request.
[CONTRIBUTING.md §2.10](../../CONTRIBUTING.md#210-review-process) requires the automated checks to
pass before a merge; which of its conditions GitHub itself enforces is set in the
[repository rules](https://github.com/constructorfabric/gears-rust/rules), not by this page. What
runs for a change is decided by each check's own workflow definition: the workflow-level `on:`
block of every workflow linked in [Automated checks](#automated-checks), and inside a workflow the
conditions of its jobs. In [ci.yml](../../.github/workflows/ci.yml) the path filters of the
`changes` job gate, among others, Clippy (with the crypto-facade check), Repo checks and Security
(cargo-deny on Ubuntu); in [codeql.yml](../../.github/workflows/codeql.yml) the `select` job decides
whether a pull request is scanned. A check whose paths a change does not touch does not run for
that change and does not gate it; the cargo-deny skip on a PR that touches no manifest, lockfile,
`deny.toml` or CI workflow or action file is recorded as [E4](#exceptions).

## Rust coding standards

| Area | Standard | Where it lives |
|---|---|---|
| Language and stack practice | Backend stack, data types, error handling (Problem Details), OpenAPI annotations | `guidelines/DNA/languages/RUST.md` (the `guidelines/DNA` submodule), indexed by [guidelines/README.md](../../guidelines/README.md) |
| Security practices for inputs, secrets, crypto use | Input validation, secrets management, dependency and crypto guidance | [guidelines/SECURITY.md](../../guidelines/SECURITY.md), [guidelines/DEPENDENCIES.md](../../guidelines/DEPENDENCIES.md) |
| Platform security behavior the code must follow | Language safety, secure ORM tenant scoping, authn/authz chain, credential storage, OAGW egress, FIPS crypto stack | [SECURITY.md §1–§5, §9](./SECURITY.md#1-rust-language-safety) |
| `unsafe` code | Forbidden in every crate that inherits the workspace lint profile: `unsafe_code = "forbid"` in the profile (`[workspace.lints.rust]` in [Cargo.toml](../../Cargo.toml)); the crates that do not inherit the profile ([E1](#exceptions), [E3](#exceptions)) or that allow `unsafe` ([E2](#exceptions)) are recorded in [Exceptions](#exceptions) | [Cargo.toml](../../Cargo.toml) |
| Logging and output | No print/debug macros in production code (dylint `DE1301 no_print_macros`) | [SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints) |
| Direct SQL bypasses | Direct SeaORM execution methods disallowed; the `SecureSelect`/`SecureUpdateMany`/`SecureDeleteMany` wrappers are the query path | [clippy.toml](../../clippy.toml) (`disallowed-methods`), [SECURITY.md §2](./SECURITY.md#2-compile-time-tenant-scoping-secure-orm) |

## Review rules

| Area | Standard | Where it lives |
|---|---|---|
| Review process | The documented merge conditions: automated checks pass, at least one maintainer approval, all conversations resolved, branch up to date with `main` | [CONTRIBUTING.md §2.10](../../CONTRIBUTING.md#210-review-process) |
| The rule set a review applies | Named rules across six modules (security, toolkit, errors, async, design, tests) plus the architecture pass, each with a severity; the modules under `docs/toolkit-pr-review/rules/` are the authoritative definitions, and `RULES.md` is the generated index kept in agreement with them and with `Cargo.toml` by `tools/scripts/toolkit-pr-review/lint.py`, which the CI `Repo checks` job runs | [docs/toolkit-pr-review/RULES.md](../toolkit-pr-review/RULES.md), [review-conventions.md](../toolkit-pr-review/review-conventions.md) |
| Security review criteria | `RUST-SEC-001` (boundary validation), `RUST-SEC-002` (response headers), `TOOLKIT-SEC-001/002` (SecureConn, PolicyEnforcer), `RUST-NO-006` (no `unsafe` without tight justification), `RUST-DEP-001` (dependency hygiene) and the rest of the CRITICAL/HIGH security rules | [docs/toolkit-pr-review/RULES.md](../toolkit-pr-review/RULES.md) |
| Design review | Architecture, data flows and public contracts of a PR or design artifact, with evidence-only findings | [guidelines/DESIGN_REVIEW.md](../../guidelines/DESIGN_REVIEW.md) |
| Automated reviewers | CodeRabbit on every PR; Graphite and Claude Code on manual trigger | [SECURITY.md §12](./SECURITY.md#12-pr-review-bots) |
| PR description | The repository PR template (description, type of change, testing, checklist) | [.github/pull_request_template.md](../../.github/pull_request_template.md) |

## Automated checks

| Check | What it enforces | Where it runs |
|---|---|---|
| Workspace lint profile | `unsafe_code = "forbid"`; clippy with the full `pedantic` group at `deny` plus named `deny` rules (`unwrap_used`, `expect_used`, `await_holding_lock`, cast and float rules, …) and one `allow` (103 named `deny` entries at the 2026-12-16 review records, head `22b9f3659`; the linked table is the source and the count is re-run by the command in [Sources](#sources)); thresholds in `clippy.toml` (cognitive complexity 20, stack size 512 KB, max 2 boolean struct fields); `allow-unwrap-in-tests` / `allow-expect-in-tests` scope the panic-call bans to non-test code | The `[workspace.lints.rust]` and `[workspace.lints.clippy]` tables of [Cargo.toml](../../Cargo.toml), [clippy.toml](../../clippy.toml) |
| Who carries the profile | Every workspace crate that opts in with `[lints] workspace = true`. As of the 2026-12-16 review records (head `22b9f3659`) 174 of 185 tracked crate manifests inherit it; the 11 that do not are listed in [Exceptions](#exceptions), and each review record states the lint-profile coverage of the release it reviews | Reproduce: `git ls-files '*Cargo.toml' \| grep -cv '^Cargo.toml$'` → 185; `git ls-files '*Cargo.toml' \| grep -v '^Cargo.toml$' \| xargs grep -A1 '^\[lints\]$' \| grep -c 'workspace = true'` → 174 |
| Clippy | `make clippy`: the whole workspace with all features, `-D warnings -D clippy::perf`, then feature by feature; PR CI lints the changed and affected packages feature by feature, and a nightly run covers the full matrix | [gears-rust.mk](../../gears-rust.mk) via [.gears-dna/gears.mk](../../.gears-dna/gears.mk), the Clippy and Clippy features jobs of [ci.yml](../../.github/workflows/ci.yml), [clippy-nightly.yml](../../.github/workflows/clippy-nightly.yml) |
| Architecture lints | Dylint rules orchestrated by `cargo-gears` (DE0706 `no_direct_sqlx`, DE0707 `drop_zeroize`, DE0708 `no_non_fips_hasher`, DE1301 `no_print_macros`, layer and API rules); the currently skipped rules and their reasons are in the manifest | [SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints), [Gears.toml](../../Gears.toml), [dylint.toml](../../dylint.toml) |
| Formatting and hygiene | `cargo fmt --check`; CRLF check; forbidden-words scan of added lines (in CI on pull requests that touch `docs/web-docs/**`, locally in the git hooks) | [fmt.yml](../../.github/workflows/fmt.yml), [crlf-check.yml](../../.github/workflows/crlf-check.yml), [forbidden-words.yml](../../.github/workflows/forbidden-words.yml) |
| Dependency policy | `cargo deny check`: a RustSec vulnerability advisory is an error unless `deny.toml` lists it under `ignore` with its reason, and the license allow-list is enforced; a yanked crate, a registry other than crates.io and a git source only produce a warning (`yanked`, `unknown-registry` and `unknown-git` are `warn`). Runs in the CI `Security (cargo-deny on Ubuntu)` job when a PR touches manifests, lockfiles, `deny.toml` or CI workflow or action files — the path filter is recorded in [Exceptions](#exceptions) | [deny.toml](../../deny.toml), [SECURITY.md §8](./SECURITY.md#8-dependency-security--cargo-deny) |
| Static analysis | CodeQL on Actions, Python and Rust: on a daily schedule, and on non-draft pull requests whose changed files the workflow's `select` job matches (Rust, Python, `.github/`) | [codeql.yml](../../.github/workflows/codeql.yml) |
| Crypto facade | Application code may not reach TLS/crypto primitives except through the facade (`tools/scripts/check_crypto_facade.py`) | The crypto-facade step of the Clippy job in [ci.yml](../../.github/workflows/ci.yml) |
| Documentation links | Offline lychee link check over tracked markdown, submodule included; `docs/web-docs/` is checked separately on the built site (`make web-docs-check`), and heading anchors are not checked | [Makefile `lychee` target](../../gears-rust.mk), [docs.yml](../../.github/workflows/docs.yml) |
| Repository rules | Gear naming, PR-review rule set agreement, packaging metadata, release configuration (the `Repo checks` job); test-container pins (a step of the `Clippy` job) | [ci.yml](../../.github/workflows/ci.yml) |
| Local hooks | A subset of these checks, scoped to what changed, as pre-commit and pre-push hooks; they help the author and can be skipped, so they gate nothing | [CONTRIBUTING.md §2.6.1](../../CONTRIBUTING.md#261-git-hooks) |
| Fuzzing | ClusterFuzzLite on pull requests that change Rust sources, manifests or the fuzzing setup, and on manual dispatch: address sanitizer, one fixed time budget shared by all fuzz targets | [clusterfuzzlite.yml](../../.github/workflows/clusterfuzzlite.yml) (triggers and budget), [SECURITY.md §10](./SECURITY.md#10-continuous-fuzzing) (fuzz targets) |

## Release and provenance rules

- **DCO 1.1** — every commit carries a `Signed-off-by` line
  ([CONTRIBUTING.md §2.7](../../CONTRIBUTING.md#27-sign-your-commits-dco)); a `DCO` check runs on
  pull requests, and on a pull request that touches `docs/web-docs/**`
  [dco-signoff.yml](../../.github/workflows/dco-signoff.yml) adds missing sign-offs.
- **Versioning** — every crate carries its own version and is bumped independently
  ([RELEASING.md, Versioning policy](../RELEASING.md#versioning-policy-as-implemented)), by the
  [SemVer rules](../../CONTRIBUTING.md#semver-rules-crates) of CONTRIBUTING.md with the
  [pre-1.0 policy](../../CONTRIBUTING.md#pre-10-policy-0x) that a `0.x` minor bump is the breaking
  release.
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
below answer for all of them.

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

Each round of review records is a dated file under [review-records/](review-records/), written once when the round is made and not edited afterwards; a later round is a new file and does not change an earlier one. A round reviews **one release and one change** in each class of [High-impact component classes](#high-impact-component-classes) against the standards above, by the document owner. Method, identical for every round:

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

## Exceptions

| ID | Scope | Exception | Reason and source |
|---|---|---|---|
| E1 | `gears/system/oagw` (`oagw`, `oagw-sdk`) | The two crate manifests carry no `[lints]` section, so the workspace lint profile — including `unsafe_code = "forbid"` at profile level and the clippy `pedantic`/deny set — is not applied to them; they are still compiled under CI's `-D warnings` and pass `make clippy` | Manifests at [gears/system/oagw/oagw/Cargo.toml](../../gears/system/oagw/oagw/Cargo.toml) and [oagw-sdk/Cargo.toml](../../gears/system/oagw/oagw-sdk/Cargo.toml) carry no lint table (reproduce: `grep -c lints <manifest>` → 0) |
| E2 | `libs/rustls-corecrypto-provider` | Opts out of lint inheritance with its own `[lints.rust]` table: `unsafe_code = "allow"` while re-stating the rest of the workspace `rust` set except `unexpected_cfgs`; it does not inherit the workspace clippy table | [libs/rustls-corecrypto-provider/Cargo.toml](../../libs/rustls-corecrypto-provider/Cargo.toml): "thin FFI wrapper over CommonCrypto; it inherently needs `unsafe`" |
| E3 | Example, fixture and tool crates | Example and trybuild-fixture crates and the workspace tools declare minimal own lint tables or none: `examples/oop-gears/calculator/calculator`, `examples/oop-gears/calculator/calculator-sdk`, `examples/oop-gears/calculator-gateway/calculator-gateway(-sdk)`, `gears/system/event-broker/event-broker-sdk` (`[lints.rust] unexpected_cfgs` for trybuild), `tools/fuzz`, `tools/gts-analyze`, `tools/xtask` (workspace tools, `publish = false`) | The manifests themselves; the crate count in [Automated checks](#automated-checks) |
| E4 | CI `Security (cargo-deny on Ubuntu)` job | Skipped by its path filter on PRs that touch no manifests, lockfiles, `deny.toml` or CI workflow or action files — it was skipped on 3 of the 5 change reviews of [review-records/2026-12-16.md](review-records/2026-12-16.md) (#6131, #6418, #4746) and ran on the other 2 | [ci.yml](../../.github/workflows/ci.yml) path filter; the check-run conclusions cited in the records |
| E5 | Test code | `clippy.toml` sets `allow-unwrap-in-tests` and `allow-expect-in-tests`: `unwrap()`/`expect()` are banned in production code, allowed in tests; the records of [review-records/2026-12-16.md](review-records/2026-12-16.md) separate the two | [clippy.toml](../../clippy.toml) |
| E6 | Dylint skips | Four architecture rules are skipped workspace-wide with written reasons (tool-path false positives and pending migrations): `de0504_client_versioning`, `de1101_tests_in_separate_files`, `de0101_no_serde_in_contract`, `de0102_no_toschema_in_contract` | [Gears.toml](../../Gears.toml) `skip` list with per-entry comments |

An exception to these standards is added to this table by the change that introduces it, with
its reason and source, the way the lint-profile table is kept true by the changes that touch it.

## Keeping the standards in use

- **Review records are dated files, written once.** Each round of records is one file under
  [review-records/](review-records/), named for its date and stating the repository head it
  was made at; a round reviews one release and one change in every high-impact class. At least one full round
  of records per quarter; a change to a rule that binds a class is reviewed in the next
  quarterly round, not by an edit to this page.
- **Exceptions are registered, not silent.** [Exceptions](#exceptions) is part of every review
  record's vocabulary: a record either passes a rule or cites an exception by ID.

## Document control

| Field | Record |
|---|---|
| Document owner | @ainetx (assignee of [#6547](https://github.com/constructorfabric/gears-rust/issues/6547)) |
| First adopted | 2026-12-16 |
| Acknowledgement | The merge of the pull request that adds this document is the recorded acknowledgement; the first dated round of review records, [2026-12-16](review-records/2026-12-16.md), puts the standards in use from the first revision |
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
- Review records: the tags, changelog entries, docs.rs pages, GitHub Releases, pull requests
  and check-run conclusions linked inline in
  [review-records/2026-12-16.md](review-records/2026-12-16.md); the review commands of the
  [method](#review-records) were run at head `22b9f3659` on 2026-12-16.
- Counts: 185 tracked crate manifests and 174 inheriting the workspace lint profile, with the
  reproduction commands shown in [Automated checks](#automated-checks); 103 named clippy
  `deny` entries plus the `pedantic` group and one `allow`, with the reproduction command
  `sed -n '/\[workspace.lints.clippy\]/,/^\[/p' Cargo.toml | grep -cE '^[[:space:]]*[A-Za-z0-9_-]+[[:space:]]*=[[:space:]]*"deny'`.
- Classification source: [#6551](https://github.com/constructorfabric/gears-rust/issues/6551)
  (impact scale criteria (a)–(e)); this item: [#6547](https://github.com/constructorfabric/gears-rust/issues/6547).
