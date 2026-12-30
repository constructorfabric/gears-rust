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

The standards are enforced by the repository's own CI and by the review of each pull request.
[CONTRIBUTING.md §2.10](../../CONTRIBUTING.md#210-review-process) states the conditions for a merge,
and the [repository rules](https://github.com/constructorfabric/gears-rust/rules) hold the ones
GitHub enforces. Not every check runs for every change: each workflow linked in
[Automated checks](#automated-checks) decides that itself, so a reviewer relies on the check runs of
the change, not on this page. A skip met in a review is recorded, as in [E4](#exceptions).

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
| The rule set a review applies | Named rules across six modules (security, toolkit, errors, async, design, tests) plus the architecture pass, each with a severity; the modules under `docs/toolkit-pr-review/rules/` are the authoritative definitions, and `RULES.md` is the index generated from them | [docs/toolkit-pr-review/RULES.md](../toolkit-pr-review/RULES.md), [review-conventions.md](../toolkit-pr-review/review-conventions.md) |
| Security review criteria | `RUST-SEC-001` (boundary validation), `RUST-SEC-002` (response headers), `TOOLKIT-SEC-001/002` (SecureConn, PolicyEnforcer), `RUST-NO-006` (no `unsafe` without tight justification), `RUST-DEP-001` (dependency hygiene) and the rest of the CRITICAL/HIGH security rules | [docs/toolkit-pr-review/RULES.md](../toolkit-pr-review/RULES.md) |
| Design review | Architecture, data flows and public contracts of a PR or design artifact, with evidence-only findings | [guidelines/DESIGN_REVIEW.md](../../guidelines/DESIGN_REVIEW.md) |
| Automated reviewers | Review bots read pull requests beside the human reviewers | [SECURITY.md §12](./SECURITY.md#12-pr-review-bots) |
| PR description | The repository PR template (description, type of change, testing, checklist) | [.github/pull_request_template.md](../../.github/pull_request_template.md) |

## Automated checks

| Check | What it is for | Defined in |
|---|---|---|
| Workspace lint profile | Forbids `unsafe` and turns error-prone patterns, such as panicking calls in production code, into build failures | `[workspace.lints]` in [Cargo.toml](../../Cargo.toml), [clippy.toml](../../clippy.toml) |
| Who carries the profile | Every workspace crate that opts in with `[lints] workspace = true`. As of the 2026-12-16 review records (head `22b9f3659`) 174 of 185 non-root manifests inherit it; the 11 that do not are listed in [Exceptions](#exceptions), and each review record states the lint-profile coverage of the release it reviews | Reproduce in a checkout of `22b9f3659`: `git ls-files '*Cargo.toml' \| grep -cv '^Cargo.toml$'` → 185; `git ls-files '*Cargo.toml' \| grep -v '^Cargo.toml$' \| xargs grep -A1 '^\[lints\]$' \| grep -c 'workspace = true'` → 174 |
| Clippy | Applies the lint profile to the workspace crates | [ci.yml](../../.github/workflows/ci.yml), [clippy-nightly.yml](../../.github/workflows/clippy-nightly.yml) |
| Architecture lints | Keep the repository's own boundaries: layering, API versioning, direct SQL, hashing and secret clean-up | [SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints), [Gears.toml](../../Gears.toml), [dylint.toml](../../dylint.toml) |
| Formatting and hygiene | Rust formatting, line endings and forbidden words | [fmt.yml](../../.github/workflows/fmt.yml), [crlf-check.yml](../../.github/workflows/crlf-check.yml), [forbidden-words.yml](../../.github/workflows/forbidden-words.yml) |
| Dependency policy | Checks dependencies for known vulnerabilities, licenses and sources with `cargo deny`; the configuration states which findings fail the check and which only warn | [deny.toml](../../deny.toml), [ci.yml](../../.github/workflows/ci.yml) |
| Static analysis | CodeQL looks for security defects in Rust, Python and workflow code | [codeql.yml](../../.github/workflows/codeql.yml) |
| Crypto facade | Application code may not reach TLS or crypto primitives except through the facade | [check_crypto_facade.py](../../tools/scripts/check_crypto_facade.py), [ci.yml](../../.github/workflows/ci.yml) |
| Documentation links | Links between the repository's markdown files point at files that exist | [docs.yml](../../.github/workflows/docs.yml), `lychee` target of [gears-rust.mk](../../gears-rust.mk) |
| Repository rules | Gear naming, agreement of the PR-review rule set, packaging metadata, release configuration and test-container pins | [ci.yml](../../.github/workflows/ci.yml) |
| Local hooks | Give the author early results from a subset of these checks; they are not a gate | [CONTRIBUTING.md §2.6.1](../../CONTRIBUTING.md#261-git-hooks) |
| Fuzzing | ClusterFuzzLite looks for crashes in parsers and validators | [clusterfuzzlite.yml](../../.github/workflows/clusterfuzzlite.yml), [fuzz targets](../../tools/fuzz) |

## Release and provenance rules

- **DCO 1.1** — every commit carries a `Signed-off-by` line
  ([CONTRIBUTING.md §2.7](../../CONTRIBUTING.md#27-sign-your-commits-dco)); a `DCO` check runs on
  pull requests and does not require the line in merge commits ([E8](#exceptions)).
- **Versioning** — every crate carries its own version and is bumped independently
  ([RELEASING.md, Versioning policy](../RELEASING.md#versioning-policy-as-implemented)), by the
  [SemVer rules](../../CONTRIBUTING.md#semver-rules-crates) of CONTRIBUTING.md with the
  [pre-1.0 policy](../../CONTRIBUTING.md#pre-10-policy-0x) that a `0.x` minor bump is the breaking
  release.
- **Releasing** — release-plz prepares and publishes the releases; what gets published and what
  gets a changelog or Release page is defined per path
  ([RELEASING.md, What gets published](../RELEASING.md#what-gets-published),
  [What gets a changelog and a GitHub Release](../RELEASING.md#what-gets-a-changelog-and-a-github-release)).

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
component classified High to its class or classes. The [review records](#review-records) sample
each class, one release and one change per round; they do not cover every component in it.

| Class | Criterion | High components |
|---|---|---|
| Access, identity, tenancy, admission and policy decisions | (a) | Flight Control, API Gateway, Account Management, AuthN Resolver, AuthN plugins (static, Firebase), OIDC AuthN plugin, AuthZ Resolver, Tenant Resolver, Policy Engine, Admission Control, Resource Group, gRPC Hub, License Resolver, License Enforcement, Toolkit Security, Toolkit Auth, Toolkit HTTP middleware, Toolkit K8s auth, Toolkit GTS, Toolkit policy evaluation |
| Credentials, secrets and keys | (b) | Account Management, Credstore, OAGW, GitHub Mirror |
| Transport across trust boundaries and cryptography | (c) | Flight Control, API Gateway, AuthN Resolver, AuthN plugins (static, Firebase), OIDC AuthN plugin, OAGW, GitHub Mirror (`gears/github-mirror`), Toolkit Security, Toolkit HTTP middleware, Toolkit HTTP proxy, rustls corecrypto provider, rustls FIPS shim, Profile 2 (Self-Hosted), Profile 3 (K8s Native), Toolkit-platform chart, FIPS build |
| Money and entitlements | (d) | BSS money (`gears/bss/libs/money`), BSS ledger (`gears/bss/ledger`), BSS pricing (`gears/bss/pricing`), BSS rate provider (`gears/bss/rate-provider`), BSS orders (`gears/bss/orders`), BSS approvals (`gears/bss/approvals`) |
| Tenant data-isolation mechanics | (e) | Toolkit DB, Toolkit GTS, AuthZ Resolver, Tenant Resolver |

Components carrying several criteria appear in each class that applies (for example the AuthZ
Resolver is in the (a) and (e) classes). The deployment profiles of class (c) have no
releases of their own; they are sampled through the components that implement their boundary
behavior.

## Review records

Each round of review records is a dated file under [review-records/](review-records/), not edited after it is merged. A later round is a new file and does not change an earlier one. A round reviews **one release and one change** in each class of [High-impact component classes](#high-impact-component-classes) against the standards above, by the document owner. The method of a round:

- **Release review** — the component's most recent release pair (`git diff <tag-1>..<tag> --
  <component path>`), checked for the release rules of
  [Release and provenance rules](#release-and-provenance-rules) and scanned for the coding
  standards' banned patterns (`unwrap()`, `expect(`, `unsafe`, print/debug macros) in added
  lines, with test code separated (`allow-unwrap-in-tests`).
- **Change review** — one security-relevant merged PR selected for the class, checked for the
  [review rules](#review-rules) (approvals, review cycle, automated checks at the PR head, DCO on
  every commit, PR description) and scanned like the release.
- **Security rules** — both reviews are additionally read against the named security rules of
  [The rule set a review applies](#review-rules) — `RUST-SEC-001` (boundary validation),
  `RUST-SEC-002` (response headers), `TOOLKIT-SEC-001`/`TOOLKIT-SEC-002` (SecureConn,
  PolicyEnforcer), `RUST-NO-006` (`unsafe` justification), `RUST-DEP-001` (manifest hygiene) —
  and the record states each rule's outcome, including the rules the reviewed delta does not
  trigger (recorded as not applicable, with what the delta touches instead).
- **Other adopted rules** — for the change, the record gives one line for each other module of the
  rule set (toolkit, errors, async, design, tests), one for the architecture pass and one for the
  [Rust coding standards](#rust-coding-standards) outside the scan: the outcome of the rules the
  change triggers, or not applicable with the reason. What a round did not assess, its file says.

The [2026-12-30 supplement](review-records/2026-12-30.md) completes the other adopted rules for
the five changes in the [first round](review-records/2026-12-16.md).

## Exceptions

| ID | Scope | Exception | Reason and source |
|---|---|---|---|
| E1 | `gears/system/oagw` (`oagw`, `oagw-sdk`) | The two crate manifests carry no `[lints]` section, so the workspace lint profile, `unsafe_code = "forbid"` included, is not applied to them | [gears/system/oagw/oagw/Cargo.toml](../../gears/system/oagw/oagw/Cargo.toml) and [oagw-sdk/Cargo.toml](../../gears/system/oagw/oagw-sdk/Cargo.toml) (reproduce: `grep -c lints <manifest>` → 0) |
| E2 | `libs/rustls-corecrypto-provider` | Opts out of lint inheritance with its own `[lints.rust]` table: `unsafe_code = "allow"` while re-stating the rest of the workspace `rust` set except `unexpected_cfgs`; it does not inherit the workspace clippy table | [libs/rustls-corecrypto-provider/Cargo.toml](../../libs/rustls-corecrypto-provider/Cargo.toml): "thin FFI wrapper over CommonCrypto; it inherently needs `unsafe`" |
| E3 | Example, fixture and tool crates | Example and trybuild-fixture crates and the workspace tools declare minimal own lint tables or none: `examples/oop-gears/calculator/calculator`, `examples/oop-gears/calculator/calculator-sdk`, `examples/oop-gears/calculator-gateway/calculator-gateway(-sdk)`, `gears/system/event-broker/event-broker-sdk` (`[lints.rust] unexpected_cfgs` for trybuild), `tools/fuzz`, `tools/gts-analyze`, `tools/xtask` (workspace tools, `publish = false`) | The manifests themselves; the crate count in [Automated checks](#automated-checks) |
| E4 | CI job `Security (cargo-deny on Ubuntu)` | It did not run on 3 of the 5 changes reviewed in [review-records/2026-12-16.md](review-records/2026-12-16.md) (#6131, #6418, #4746), whose files its conditions did not select, and ran on the other 2 | The job's conditions in [ci.yml](../../.github/workflows/ci.yml); the check-run conclusions cited in the records |
| E5 | Test code | `clippy.toml` sets `allow-unwrap-in-tests` and `allow-expect-in-tests`: `unwrap()`/`expect()` are banned in production code, allowed in tests; the records of [review-records/2026-12-16.md](review-records/2026-12-16.md) separate the two | [clippy.toml](../../clippy.toml) |
| E6 | Dylint skips | Four architecture rules are skipped workspace-wide with written reasons (tool-path false positives and pending migrations): `de0504_client_versioning`, `de1101_tests_in_separate_files`, `de0101_no_serde_in_contract`, `de0102_no_toschema_in_contract` | [Gears.toml](../../Gears.toml) `skip` list with per-entry comments |
| E7 | HTTP response headers (`RUST-SEC-002`) | The gateway router has no shared layer that sets the response headers the rule names; found in the review of #6152 in [review-records/2026-12-16.md](review-records/2026-12-16.md), and older than that change | Tracked in [#4888](https://github.com/constructorfabric/gears-rust/issues/4888); the related verification item is [#6603](https://github.com/constructorfabric/gears-rust/issues/6603) |
| E8 | Sign-off on merge commits | [CONTRIBUTING.md §2.7](../../CONTRIBUTING.md#27-sign-your-commits-dco) asks for `Signed-off-by` on every commit and exempts none, but the `DCO` check does not require it in a merge commit, so a merge commit can land without it; found in the review of #6444 in [review-records/2026-12-16.md](review-records/2026-12-16.md) | The check's per-commit table for [#6444](https://github.com/constructorfabric/gears-rust/runs/151501444764): "Skipped: sign-off not required in merge commit"; the repository holds no configuration of its own for the check |
| E9 | GitHub Mirror migration (`TOOLKIT-SEC-001`) | The migration uses the schema manager's connection to add and drop the scope column. Only the SQL rule exempts migrations | A migration gets its connection from `SchemaManager`, and a change of the table layout has no tenant to scope. See the review of [#6444](review-records/2026-12-30.md#github-mirror) |
| E10 | Receipt labels (`RUST-SEC-001`) | Plan authoring limits do not enforce a length limit when Orders or Pricing decodes a stored label | The limits apply to writes only, so that an older code or name over a limit stays readable ([domain/caps.rs](https://github.com/constructorfabric/gears-rust/blob/22b9f36598d6fb8c41537960f1f022e1b8ac2a51/gears/bss/pricing/pricing/src/domain/caps.rs)). See the review of [#6418](review-records/2026-12-30.md#pricing-and-orders) |
| E11 | Generated batch endpoint (`TOOLKIT-REST-002`, `TOOLKIT-REST-003`, `TOOLKIT-ERR-001`) | The platform contract generates the OpenAPI operation, context extraction and error response in place of the handwritten handler forms | The handler is generated from the SDK contract, so no handwritten handler carries the forms the rules name. See the review of [#6152](review-records/2026-12-30.md#authorization-resolver) |
| E12 | GitHub Mirror resume (`RUST-ERR-001`, `RUST-NO-007`) | An unreadable stored scope is logged and read as absent, so a resume uses the configured scope instead of failing. The doc comment of the resume function still describes the configured scope only | [DESIGN.md](https://github.com/constructorfabric/gears-rust/blob/b34d94bce5e6f0cf37de74169b7906843e283623/gears/github-mirror/docs/DESIGN.md) documents the fallback (line 366). See the review of [#6444](review-records/2026-12-30.md#github-mirror) |
| E13 | Cancel-safety comments (`RUST-ASYNC-001`) | `buffer_body_stream` (#6131) and `evaluate_batch_concurrently` (#6152) run under a timeout without the `// cancel-safe:` comment the rule asks for | A timeout discards the partial buffer before dispatch. Dropping the read-only batch releases its permits. See the reviews of [#6131](review-records/2026-12-30.md#outbound-api-gateway) and [#6152](review-records/2026-12-30.md#authorization-resolver) |
| E14 | Property tests (`RUST-TEST-001`) | The stored sync scope (#6444), the declared-length check (#6131) and the receipt's plan label (#6418) have example tests only | The examples check scope fallback, mismatched lengths and old and malformed receipts. The existing codec properties do not vary the plan label. See the reviews of [#6444](review-records/2026-12-30.md#github-mirror), [#6131](review-records/2026-12-30.md#outbound-api-gateway) and [#6418](review-records/2026-12-30.md#pricing-and-orders) |

An exception to these standards is added to this table by the change that introduces it, with
its reason and source, the way the lint-profile table is kept true by the changes that touch it.

## Keeping the standards in use

- **Review records are dated files, unchanged after merge.** Each round of records is one file under
  [review-records/](review-records/), named for its date and stating the repository head it
  was made at; a round reviews one release and one change in every high-impact class. At least one full round
  of records per quarter; a change to a rule that binds a class is reviewed in the next
  quarterly round, not by an edit to this page.
- **Exceptions are registered, not silent.** [Exceptions](#exceptions) is part of every review
  record's vocabulary: a rule passes, does not apply, is not triggered or was not assessed, or the
  record cites an exception by ID.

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
- Counts: at `22b9f3659`, 174 of 185 non-root manifests inherit the workspace lint profile, with the
  reproduction commands shown in [Automated checks](#automated-checks).
- Classification source: [#6551](https://github.com/constructorfabric/gears-rust/issues/6551)
  (impact scale criteria (a)–(e)); this item: [#6547](https://github.com/constructorfabric/gears-rust/issues/6547).
