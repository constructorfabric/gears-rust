---
description: "Gears versioning guidelines: how versioning works, what developers do when they change a crate, how to check a change, and the work still needed."
status: proposed
---

# Gears versioning


<!-- toc -->

- [What applies today](#what-applies-today)
- [1. How versioning works](#1-how-versioning-works)
  - [1.1 Maturity](#11-maturity)
  - [1.2 Publishing](#12-publishing)
  - [1.3 Crates versioning](#13-crates-versioning)
  - [1.4 APIs versioning](#14-apis-versioning)
  - [1.5 GTS versioning](#15-gts-versioning)
  - [1.6 Crates lifecycle](#16-crates-lifecycle)
  - [1.7 DB migrations](#17-db-migrations)
- [2. What to do when you change a crate](#2-what-to-do-when-you-change-a-crate)
  - [2.1 Fix a bug with no public change](#21-fix-a-bug-with-no-public-change)
  - [2.2 Add a compatible Rust interface change](#22-add-a-compatible-rust-interface-change)
  - [2.3 Break a Rust interface](#23-break-a-rust-interface)
  - [2.4 Break a Stable REST contract](#24-break-a-stable-rest-contract)
  - [2.5 Add a new Alpha API (Rust or REST)](#25-add-a-new-alpha-api-rust-or-rest)
  - [2.6 Add a new Beta API (Rust or REST)](#26-add-a-new-beta-api-rust-or-rest)
  - [2.7 Change an Alpha API (Rust or REST)](#27-change-an-alpha-api-rust-or-rest)
  - [2.8 Change or remove a Beta API (Rust or REST)](#28-change-or-remove-a-beta-api-rust-or-rest)
  - [2.9 Promote an API to Beta or Stable](#29-promote-an-api-to-beta-or-stable)
  - [2.10 Change a GTS schema](#210-change-a-gts-schema)
  - [2.11 Add a database migration](#211-add-a-database-migration)
  - [2.12 Ship a fix to an older line](#212-ship-a-fix-to-an-older-line)
  - [2.13 Promote the gear to a new project level](#213-promote-the-gear-to-a-new-project-level)
  - [2.14 Rules that always apply](#214-rules-that-always-apply)
- [3. How to check your change and your PR](#3-how-to-check-your-change-and-your-pr)
  - [3.1 Before you push](#31-before-you-push)
  - [3.2 On the pull request](#32-on-the-pull-request)
  - [3.3 Is the change backward compatible?](#33-is-the-change-backward-compatible)
- [4. Planned work needed to support the process (this section to be converted to tasks once document approved and merged)](#4-planned-work-needed-to-support-the-process-this-section-to-be-converted-to-tasks-once-document-approved-and-merged)
  - [4.1 ToolKit](#41-toolkit)
  - [4.2 cargo gears](#42-cargo-gears)
  - [4.3 CI](#43-ci)
  - [4.4 Gearbox and gear.gdl](#44-gearbox-and-geargdl)
  - [4.5 Process and docs](#45-process-and-docs)

<!-- /toc -->

This page is the developer guide to the sixteen proposed versioning ADRs, listed in the [ADR index](../docs/adrs/versioning/README.md). The ADRs are the source of truth and hold the reasons behind each rule; this page states only the rules. [docs/MATURITY.md](../docs/MATURITY.md) defines the gear maturity levels, their obligations and how a gear is promoted; this page covers versions, API levels and releases. The [overview deck](../docs/adrs/versioning/gears-release-policy-overview.pptx) presents the same content as slides (decisions on slide 3, cheat sheet on slide 30). Section 1 explains how versioning works, grouped by topic. Section 2 has one chapter per kind of change, split into what a developer does and what the tools do automatically. Section 3 shows how to check a change and its PR, and section 4 the work still needed. What `cargo gears` will check is listed in section 4.2.

## What applies today

The policy is proposed, and most of its tooling is planned. A rule marked "in force" binds a change today. For a rule marked "not available", do not write the attributes or configuration this page shows: they do not exist yet and the code will not compile.

| Rule | Today | Waits for |
|---|---|---|
| Crate bump from conventional commits and `cargo-semver-checks` (chapters 2.1–2.3) | In force. `cf-gears-file-parser` is opted out of the SemVer check | - |
| REST breaking changes | In force, without levels: `oasdiff` fails a break in any operation unless the PR has the `breaking-api-acknowledged` label | The level-aware gate ([4.3](#43-ci)) |
| Major-only API identifier (`/v1`, never `/v1beta1`) | In force, by review | The macro check ([4.1](#41-toolkit)) |
| API levels, markers and opt-in (chapters 2.5–2.9) | Not available. Every API is checked as in the row above | [4.1](#41-toolkit), [4.3](#43-ci) |
| Deprecation (chapter 2.4) | Rust `#[deprecated]` and a changelog entry work today | `#[toolkit::deprecated]`, the OpenAPI flag and the response headers ([4.1](#41-toolkit)) |
| Gear levels in `gear.gdl` | Not recorded yet: `gear.gdl` holds `experimental` or `preview` | Gearbox values and the classification of every gear ([4.4](#44-gearbox-and-geargdl)) |
| A shipped migration is never edited | In force, by review. The Sandbox exemption starts once gears are classified | The `cargo gears` check ([4.2](#42-cargo-gears)) |
| A migration bumps at least the minor | In force, raised by hand in the release PR (chapter 2.11) | The bump floor ([4.2](#42-cargo-gears)) |
| Migration class and `Schema:` line | By hand: in the PR description and the changelog | `MigrationClass`, the start-up guard and the lock ([4.1](#41-toolkit)) |
| GTS schema compatibility | In force: the Types Registry check runs in CI. The crate bump is raised by hand | The bump floor ([4.2](#42-cargo-gears)) |
| Support entries, LTS lines and backports | No line is declared, so no line gets a backport | The GDL schema ([4.4](#44-gearbox-and-geargdl)) |
| `cargo gears` release checks | Not available. Reviewers apply the rules by hand | [4.2](#42-cargo-gears) |

## 1. How versioning works

The decisions are grouped by topic. Each topic states the rules of its ADRs; the options considered and the reasons are in the ADRs.

### 1.1 Maturity

Sources: [ADR 0001](../docs/adrs/versioning/0001-project-maturity-levels.md), [ADR 0002](../docs/adrs/versioning/0002-maturity-names.md). The levels, the obligations of each and the promotion procedure are in [docs/MATURITY.md](../docs/MATURITY.md); this section only summarizes them.

#### Three adoption levels (ADR 0001)

A gear has one project level, recorded in `gear.gdl`:

| Level | Who uses the gear |
|---|---|
| 1 | Only the developing team or its vendor, or nobody yet |
| 2 | Other vendors, typically through work with Steering Committee members |
| 3 | Teams outside the initial group, from public documentation and documented contracts |

Publishing a crate or starting a new release family never changes the level.

#### Names, semantics and promotion from CNCF (ADR 0002)

- The levels are **Sandbox → Incubating → Graduated**, with the CNCF semantics: explore, integrate, depend on.
- Promotion is one pull request that changes the level in `gear.gdl` and shows the evidence. The **Steering Committee** reviews and approves it. A gear is never promoted for its age, releases or downloads.
- alpha, beta and rc are build stages in crate versions, not project levels. A **Graduated** gear can publish `2.0.0-alpha.1`.
- ToolKit libraries (`libs/**`) are not gears and have no `gear.gdl`; their level follows their crate version: `0.0.x` Sandbox, `0.x.y` Incubating, `x.y.z` Graduated. This is the only place where a version implies a level.

### 1.2 Publishing

Sources: [ADR 0003](../docs/adrs/versioning/0003-publication-channel.md).

- Public gear, SDK and plugin crates are published on [crates.io](https://crates.io/search?q=cf-gears) under one package name from the first public release.
- Every crate has `cf-gears-` prefix.
- Private crates and test helpers use `publish = false`. A pre-release suffix is not access control.
- A published version is never overwritten. A bad release is fixed with a new version and yanked.

### 1.3 Crates versioning

Sources: [ADR 0004](../docs/adrs/versioning/0004-crate-versions.md), [ADR 0005](../docs/adrs/versioning/0005-maturity-version-constraints.md), [ADR 0006](../docs/adrs/versioning/0006-gear-sdk-plugin-compatibility.md).

#### Crate versions and planned majors (ADR 0004)

- `0.0.x` snapshots while the REST, Rust, GTS or DB interfaces change frequenty, `0.1.0-alpha.N` for a named first release preview, and `0.1.0` once patches stay compatible.
- Cargo reads the version as follows. In `0.0.z` every release breaks. In `0.y.z` a minor breaks. In `x.y.z` a major breaks.
- Pre-releases are only `-alpha.N`, `-beta.N` and `-rc.N`, dotted and numbered.
- If the changed code adds any database migration, the release bumps at least the minor version. In `0.0.z`, where every release is its own line, it takes the next snapshot. A patch of a `0.y.z` or `x.y.z` crate never includes a migration.
- Grouping breaking changes into a **planned major** is recommended. Between majors, deprecate. In a major window, publish `(x+1).0.0-alpha.N` pre-releases, then `(x+1).0.0`.

#### Maturity sets minimum versions (ADR 0005)

- Mandatory, for every published crate (`publish = true`) at any project level: a crate with a Stable API needs `≥ 0.1.0`. In an **Incubating** or **Graduated** gear, an API without an Alpha or Beta marker is Stable by default, so it is covered. A **Sandbox** gear that explicitly marks an API Stable is covered too. In a **Sandbox** gear, unmarked APIs are unlevelled and fit any version. Alpha and Beta APIs are allowed in any version, including `0.0.z`, so owners can experiment with them in Sandbox without bumping the version or promoting the gear.
- Recommended, not enforced: **Sandbox** `0.0.x`, **Incubating** `0.x.y`, **Graduated** `x.y.z`. A Sandbox gear may publish any version. For a gear, a version never implies a level, and a promotion does not itself change a version. After Sandbox → Incubating, unmarked APIs become Stable, so mark what is not ready as Alpha or Beta or move the crate to `0.1.0` (chapter 2.13).
- **FUTURE:** `cargo gears check maturity-versions` enforces the mandatory rule. `cargo gears` may raise a bump, never lower it.

#### Each crate has its own version (ADR 0006)

- Gear, SDK and plugin crates are versioned independently. A crate is bumped only when its own contract changes.
- Two copies of one SDK in an application have different Rust type identities, so a ClientHub lookup across copies fails. Test a real provider and consumer together.

### 1.4 APIs versioning

Sources: [ADR 0007](../docs/adrs/versioning/0007-api-maturity-levels.md), [ADR 0008](../docs/adrs/versioning/0008-api-version-identifier.md), [ADR 0009](../docs/adrs/versioning/0009-api-compatibility.md), [ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md), [ADR 0011](../docs/adrs/versioning/0011-api-non-stable-access.md), [ADR 0012](../docs/adrs/versioning/0012-api-deprecation-removal.md). What to do for each kind of API change is in chapters 2.4–2.9.

#### Recommendation: API levels start at Incubating (ADR 0007)

A **Sandbox** gear is exploratory as a whole, so it is recommended, not enforced, to declare API levels only from **Incubating** on. In a Sandbox gear, an API without a level marker is **unlevelled**. A Sandbox gear may still mark an API; a marked API follows the rules of its level, with its gates.

| | Unlevelled API (**Sandbox** gear) | API with a level |
|---|---|---|
| Promise | None, like Alpha | Alpha, Beta or Stable per API |
| Access | Compiled and served whenever the gear is deployed. Deploying the gear is the opt-in | Alpha and Beta are opt-in (below); Stable is always served |
| REST breaks | Allowed in any release | Per level |
| Rust breaks | Cargo rules still apply: a break takes a breaking version | The same |
| Deprecation | Not required. Note changes and removals in the changelog | Per level (below) |
| What clients see | `x-gear-maturity: sandbox` and `x-stability-level: alpha` in OpenAPI, a Sandbox banner, and `Gears-API-Level: sandbox` | Per level (below) |

When a gear is promoted to Incubating, every API it does not mark becomes Stable. Mark what is not ready as Alpha or Beta before the vote (chapter 2.13).

#### API maturity: Alpha, Beta, Stable (ADR 0007)

The level applies to a contract major (`/billing/v2`) or to a single operation in it. An operation can be lower than its contract, never higher.

| | Alpha | Beta | Stable |
|---|---|---|---|
| Promise | None, in REST or in Rust | A frozen preview, likely replaced by a Stable contract in the upcoming major | Production contract |
| Change in place | Any time | Never; add an Alpha operation or an Alpha major | Never; a break needs a new contract major |
| Rust SDK | Compiled only when the build opts in | Always compiled, covered by SemVer | Always compiled |
| Served over REST and gRPC | When the deployer opts in: `api:` in the gear's deployment config, and a binary built with `--cfg gears_alpha_api` | When the deployer opts in: `api:` in the gear's deployment config | Always |
| Removal | Any release | In a breaking release of the crate, once promoted or replaced | Deprecate the major; serve it as long as the `gear.gdl` support entry promises |

#### Version identifier: major only (ADR 0008)

The version stays major-only: `/billing/v2`, never `/billing/v2beta1`. A Beta → Stable promotion changes nothing for clients. A new contract major is needed only to break a Stable contract, to change a Beta one, or to replace Beta with a different Stable contract.

#### Breaking changes (ADR 0009)

- A change is breaking when a client that worked before can fail after it. oasdiff's `breaking` rules define it for REST, and Cargo SemVer for the Rust SDK.
- Clients ignore response fields they do not know, so adding one is not breaking.
- Alpha breaks are allowed. Beta never breaks in place; it is only removed. Stable never breaks, and a level never goes down.

#### API Markers (ADR 0010)

- The level is declared once in code, and every marker a client sees is derived from it: the OpenAPI extensions and description banner, the Rust doc line, the `.proto` comment, and the `Gears-API-Level` response header.
- A Stable API carries no banner and no header.

#### Opting in to Alpha and Beta (ADR 0011)

- Alpha and Beta APIs are off by default. A deployment turns them on in its configuration, per gear, contract or operation. An API that is not served returns `404`.
- Alpha code is also compiled only when the binary's builder opts in with a `cfg` per gear.
- A client sends nothing extra, for Alpha and for Beta: no request header, no query value and no different URL. The same request works once the deployment serves the API. Rust callers need nothing at run time either; only the Alpha build `cfg`.
- Why the deployment decides, and not a request header: [ADR 0011, option D](../docs/adrs/versioning/0011-api-non-stable-access.md#d-a-request-header-per-call).

#### Deprecation and removal (ADR 0012)

These rules apply to every API with a level. Change or remove an unlevelled API of a **Sandbox** gear in any release with a changelog note; deprecation markers are optional.

- A deprecated API is visible in OpenAPI, as a compiler warning in the SDK, and in the `Deprecation` and `Link` response headers. `Sunset` is sent only when the owner announced a date.
- Deprecation never changes the level. There is no fixed deprecation period: a crate line keeps an API for as long as its `gear.gdl` support entry supports that line.
- Alpha: remove in any release. Beta: remove in a breaking release of the crate. Stable: deprecate first, then remove the whole major in a breaking release once its replacement is Stable.

### 1.5 GTS versioning

Sources: [ADR 0013](../docs/adrs/versioning/0013-gts-maturity.md).

- The profile is read from the GTS identifier: `v0~` is Unstable and can change shape, `v0.N~` minors are immutable, and `v1~` and up is Stable under the normal compatibility rules.
- A Stable schema cannot refer to an Unstable one, and a Stable API cannot use one. To graduate a schema, register a new major and migrate references.
- A compatible schema change bumps the crate that registers it: a patch in `0.y.z`, a minor in `x.y.z`. **FUTURE:** `cargo gears` raises the bump.

### 1.6 Crates lifecycle

Sources: [ADR 0014](../docs/adrs/versioning/0014-release-line-support.md), [ADR 0015](../docs/adrs/versioning/0015-branching-backports.md).

#### Support declarations and LTS (ADR 0014)

- The gear's `gear.gdl` on `main` is the only place that declares support. Each entry lists the package, line, LTS flag, bug-fix end date, security end date and owner. The public support table in the docs is generated from it; no README holds a hand-written copy.
- Only an LTS line has a commitment. An LTS line starts at `0.y.0` (`y ≥ 1`) or `x.0.0` (`x ≥ 1`) and takes patches only, so its schema never changes.
- An announced end date is never shortened.

#### Release branches on demand (ADR 0015)

- Develop on `main`. A maintenance branch is cut from the verified release commit only when an LTS line needs a fix.
- Fix on `main` first, then cherry-pick. A backport is a patch, so it never includes a migration or a break.
- A `0.0.x` snapshot gets its fix in the next snapshot.

### 1.7 DB migrations

Sources: [ADR 0016](../docs/adrs/versioning/0016-db-migration-versioning.md).

- **If the changed code adds any database migration, the release bumps at least the minor version. In `0.0.z`, where every release is its own line, it takes the next snapshot. A patch of a `0.y.z` or `x.y.z` crate never includes a migration.**
- Each migration has a class:
  - **Light:** drop-in.
  - **Heavy:** compatible, but the upgrade may take a long time on a large data volume, needs a manual step, or needs a prerequisite.
  - **Contract:** the previous release no longer works.
- Bumps by class:

  | | Light | Heavy | Contract |
  |---|---|---|---|
  | `0.0.z` | next snapshot | next snapshot | next snapshot; a fresh database may be needed |
  | `0.y.z` | next minor | next minor + impact in release notes | next minor + upgrade floor |
  | `x.y.z` | minor | minor + impact in release notes | major + upgrade floor |

- A breaking change goes expand → stop using → contract over three releases. The Contract release names the stop-use release as its upgrade floor. The split and the floor are required from **Incubating** on. A **Sandbox** gear at any crate version, and any `0.0.z` crate, may skip them and say "requires a fresh database".
- Every release with migrations has a `Schema:` line in its changelog. A backport never includes a migration.

## 2. What to do when you change a crate

Each chapter covers one kind of change and has two parts:
- **You do:** the steps a developer must take by hand. Nothing else does them.
- **Done automatically:** what the macros, CI and release tools do from there, including the crate version bump.

Version rules differ by version form, not by project level:
- `0.0.z`: every release is its own line.
- `0.y.z`: a minor breaks.
- `x.y.z`: a major breaks.

The pairing with **Sandbox**, **Incubating** and **Graduated** is only the recommendation from ADR 0005.

API rules depend on whether an API has a level. Chapters 2.4–2.9 apply to APIs with a level. A **Sandbox** gear is recommended not to declare levels; for its unlevelled APIs, change or remove a REST API in any release and note it in the changelog. Rust changes still follow chapters 2.2 and 2.3, because Cargo's rules apply at every level.

**FUTURE** marks a tool or feature that does not exist yet. Until it does, reviewers apply its rule by hand. Section 4 lists the work.

Five tools take part:
- **ToolKit macros** (`#[toolkit::contract]`, `#[toolkit::rest_contract]`, and the FUTURE `#[toolkit::maturity]` and `#[toolkit::deprecated]`) generate the SDK gates, OpenAPI markers, routes and response headers from what you declare.
- **release-plz** proposes the bump in the release PR, from conventional commits (`fix:` gives a patch, `feat:` an addition, `!` or `BREAKING CHANGE:` a break) and from `cargo-semver-checks`.
- **`cargo-semver-checks`** (run by release-plz) detects Rust breaks, even without a commit marker.
- **`oasdiff`** checks the OpenAPI document by level in CI.
- **FUTURE: `cargo gears`** release checks raise the bump when an ADR asks for more than release-plz proposes, never lowers it, and fails releases that break the rules ([section 4.2](#42-cargo-gears)).

A developer never edits the crate version by hand, except to open or close a planned major (chapter 2.3) or to take a recommended version after a gear promotion (chapter 2.13). Until `cargo gears` exists there is one more case: raising a bump that release-plz cannot see, in the release PR (chapter 2.11).

### 2.1 Fix a bug with no public change

**You do:**
- Commit with `fix:`.
- If an LTS line is affected, cherry-pick the fix to that line's release branch after the merge (chapter 2.12).

**Done automatically:**
- release-plz proposes the patch: `0.0.5 → 0.0.6`, `0.1.2 → 0.1.3`, `1.2.3 → 1.2.4`.

### 2.2 Add a compatible Rust interface change

**You do:**
- Give any new trait method a default body, so existing implementors keep compiling.
- Commit with `feat:`.

**Done automatically:**
- release-plz proposes `0.0.5 → 0.0.6`, `0.1.2 → 0.1.3` or `1.2.3 → 1.3.0`.
- `cargo-semver-checks` confirms that nothing broke. If it finds a break, release-plz proposes the breaking bump instead (chapter 2.3).
- In `0.0.z` every snapshot is its own line, so consumers must update their manifest to get the change.

### 2.3 Break a Rust interface

**You do:**
- Mark the commit with `!` or `BREAKING CHANGE:`.
- Test ClientHub registration and lookup with both SDK copies, because two copies have different Rust type identities ([ADR 0006](../docs/adrs/versioning/0006-gear-sdk-plugin-compatibility.md)).
- In `x.y.z`, prefer a **planned major** ([ADR 0004](../docs/adrs/versioning/0004-crate-versions.md#grouping-breaking-changes-into-a-planned-major)):
  1. Between majors, add the replacement and mark the old item deprecated. Link it to the gear's next-major tracking issue.
  2. Open the window in an ordinary PR to `main` that sets the crate version to `(x+1).0.0-alpha.1`. Other crates keep releasing.
  3. Merge the held removals.
  4. Close the window the same way, with `(x+1).0.0`.

  You can set the version in two places. Prefer the first:
  - **A PR to `main`** (above). The version stays on `main`, so every later release PR starts from it.
  - **The release PR**, which release-plz's FAQ documents for correcting a proposed version. It takes effect only when that release PR is merged ([RELEASING.md](../docs/RELEASING.md) describes this way).

  Either tool sets the version, and both produce the same diff:
  - `release-plz set-version <crate>@(x+1).0.0-alpha.1` edits the crate's `Cargo.toml` and the heading of its changelog.
  - Editing `version` in the crate's `Cargo.toml` by hand also works. release-plz documents both.

  In both cases, also update the crate's entry in the root `Cargo.toml` `[workspace.dependencies]` (`version = "…"`), because a `x.y` requirement does not accept a `(x+1).0.0-alpha.N` version. No special permission is needed: the PR is reviewed like any other change, by the gear's CODEOWNERS. release-plz then publishes that version. Check on the first window that its release PR does not bump the pre-release again (section 4).

**Done automatically:**
- `cargo-semver-checks` detects the break, and release-plz proposes `0.0.5 → 0.0.6`, `0.1.2 → 0.2.0` or `1.2.3 → 2.0.0`.
- Inside a planned-major window, release-plz publishes pre-releases, which existing `x.y` requirements do not pick up.
- **FUTURE: `cargo gears`** warns about a major outside a window. It is allowed.

### 2.4 Break a Stable REST contract

> **Partly available.** Adding `/v2` next to `/v1` works today. `#[toolkit::deprecated]`, the OpenAPI `deprecated` flag and the response headers need the ToolKit work in [section 4.1](#41-toolkit). Until it lands, put Rust's `#[deprecated(since, note)]` on the SDK item and add a `Deprecated` entry to the changelog.

Not applicable to the unlevelled APIs of a **Sandbox** gear: change or remove them in any release with a changelog note (chapter 2 intro). It applies only to APIs marked Stable.

**You do:**
- Never break it in place. Add a new contract major next to the old one: a new trait (`PaymentApiV2`) with its REST projection (`base_path = "/billing/v2"`), and keep serving `/v1`. The new major can start as Alpha or Beta (chapters 2.5 and 2.6).
- Mark `/v1` with `#[toolkit::deprecated(since, date, note)]` on the contract trait, and name the replacement in `note`. `since` is the crate version and `date` the deprecation date. Set `sunset` only if you announce a removal date, and never earlier than the support-table end date ([ADR 0012](../docs/adrs/versioning/0012-api-deprecation-removal.md)). The same attribute deprecates a single method.
- Commit with `feat:`.

**Done automatically:**
- `oasdiff` blocks any in-place Stable break.
- The new trait is a Rust addition, so release-plz proposes `0.1.2 → 0.1.3` or `1.2.3 → 1.3.0`. A Stable contract needs `≥ 0.1.0`, so this does not apply to `0.0.z`.
- From the deprecation: OpenAPI gets `deprecated: true`, SDK callers get a compiler warning, and `/v1` responses carry `Deprecation` and `Link: <...>; rel="deprecation"`, plus `Sunset` once you set a date.
- `/v1` stays served for as long as the line's support entry in `gear.gdl` supports it.

### 2.5 Add a new Alpha API (Rust or REST)

> **Not available yet.** The attributes, the builder method, the `cfg` and the `api:` configuration in this chapter need the ToolKit work in [section 4.1](#41-toolkit). Until it lands, do not write them: the code will not compile. Every REST operation is checked as it is today ([What applies today](#what-applies-today)).

**Why and when.** Alpha is optional. It is recommended from **Incubating** on, for a new API that is still unstable and comes with no guarantee. In a **Sandbox** gear, every unlevelled API already has no promise, so Alpha adds no protection there, yet a gear owner can still try it to learn how it works before promotion.

What it gives you as the gear developer:
- **Freedom to iterate.** Change or remove the API in any release, with no breaking version, no deprecation and no `oasdiff` failure (chapter 2.7).
- **Real feedback early.** Integrators can try it on a real deployment before you commit to its shape.
- **No risk to existing users.** It is not compiled without the `cfg` and not served without the deployment opting in, so nobody depends on it by accident. Your Stable promise stays intact.
- **A cheap way out.** If the idea does not work, delete it in the next release.

When it is ready, promote it to Beta or Stable without changing its path (chapter 2.9).

An API has up to three parts: the Rust method that ClientHub callers use, the REST endpoint, and the code behind them (the gear's `impl`, the DTOs and the axum handler). Alpha code is compiled only when the binary is built with `--cfg gears_alpha_api="<gear>"`. So every part that refers to the new API must be compiled out with it, or the normal build fails. `#[toolkit::maturity(alpha, gear = "<gear>")]` does that, and also adds the doc banner ([ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md#7-introduce-a-new-alpha-or-beta-api)).

**What you annotate:**

| Part | Marker |
|---|---|
| Rust SDK trait method | `#[toolkit::maturity(alpha, gear = "<gear>")]` + a default body. Inside a `#[toolkit::contract]` trait, `#[toolkit::maturity(alpha)]` |
| DTOs used only by the new API | `#[toolkit::maturity(alpha, gear = "<gear>")]` |
| Gear's `impl` method | `#[toolkit::maturity(alpha, gear = "<gear>")]` |
| REST endpoint, hand-written | `.maturity(ApiMaturity::Alpha)` on the `OperationBuilder` |
| axum handler and route registration | in a module with `#[toolkit::maturity(alpha, gear = "<gear>")]`, called under `#[cfg(..)]` |
| REST endpoint, `#[toolkit::rest_contract]` method | `#[toolkit::maturity(alpha, gear = "<gear>")]` |

**You do (hand-written gear, for example `file-parser`):**

1. Add the Rust method to the SDK trait, with a default body so other implementors keep compiling. Mark the method and its DTOs:

   ```rust
   // file-parser-sdk/src/client.rs
   #[async_trait]
   pub trait FileParserClientV1: Send + Sync {
       async fn parse_local(&self, /* … */) -> Result<ParsedDocument, FileParserError>; // Stable, unchanged

       #[toolkit::maturity(alpha, gear = "file-parser")]
       async fn parse_batch(&self, ctx: &SecurityContext, req: ParseBatchRequest)
           -> Result<ParseBatchResponse, FileParserError> {
           /* default body: report the operation as unimplemented */
       }
   }

   #[toolkit::maturity(alpha, gear = "file-parser")]
   pub struct ParseBatchRequest { /* … */ }           // the same on ParseBatchResponse
   ```

2. Implement it in the gear, with the same attribute, so the `impl` method is compiled out with the trait method:

   ```rust
   // file-parser/src/domain/local_client.rs
   #[async_trait]
   impl FileParserClientV1 for FileParserLocalClient {
       #[toolkit::maturity(alpha, gear = "file-parser")]
       async fn parse_batch(&self, ctx: &SecurityContext, req: ParseBatchRequest)
           -> Result<ParseBatchResponse, FileParserError> {
           self.service.parse_batch(ctx, req).await
       }
   }
   ```

3. Add the REST endpoint. Put the route and its handler in one module with the attribute, set the level on the `OperationBuilder`, and call the module under the same `cfg`. The call uses a plain `#[cfg]`, because Rust does not allow attribute macros on statements:

   ```rust
   // file-parser/src/api/rest/routes.rs
   pub fn register_routes(mut router: Router, openapi: &dyn OpenApiRegistry, /* … */) -> Router {
       // … existing Stable routes, unchanged …

       #[cfg(any(gears_alpha_api = "all", gears_alpha_api = "file-parser"))]
       { router = alpha::register(router, openapi); }
       router
   }

   #[toolkit::maturity(alpha, gear = "file-parser")]   // compiles the module only with the cfg
   mod alpha {
       pub(super) fn register(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
           OperationBuilder::post("/file-parser/v1/parse-batch")
               .operation_id("file_parser.parse_batch")
               .maturity(ApiMaturity::Alpha)
               .summary("Parse several files in one call")
               .authenticated()
               .handler(parse_batch)
               .json_request::<ParseBatchRequest>(openapi, "Files to parse")
               .json_response_with_schema::<ParseBatchResponse>(openapi, StatusCode::OK, "Parsed files")
               .standard_errors(openapi)
               .register(router, openapi)
       }

       async fn parse_batch(/* axum extractors */) -> ApiResult<Json<ParseBatchResponse>> {
           /* call the domain service */
       }
   }
   ```

4. Run `make openapi` (or `make openapi GEAR=<gear>`, faster) and commit `docs/api/api.json`. CI's API Contracts job regenerates the document and fails if the committed copy differs. Commit the change with `feat:`.
5. Check the result as section 3 describes. Build both with and without the `cfg`.
6. To try it, turn it on in two places ([ADR 0011](../docs/adrs/versioning/0011-api-non-stable-access.md)):
   - **Build:** compile the binary with the Alpha code included. Start-up fails if the configuration enables Alpha in a binary built without it.

     ```bash
     RUSTFLAGS='--cfg gears_alpha_api="file-parser"' cargo build    # this gear only
     # RUSTFLAGS='--cfg gears_alpha_api="all"' cargo build          # every gear
     ```

   - **Deployment configuration:** say which Alpha APIs the deployment serves, in the gear's `config` section. Pick one of the options; the most specific wins (operation, then contract, then gear):

     ```yaml
     gears:
       file-parser:
         config:
           api:
             operations:                       # option 1: one operation
               file_parser.parse_batch: alpha
             # contracts:                      # option 2: a whole contract major
             #   v2: alpha
             # maturity: alpha                 # option 3: every Alpha and Beta API of the gear
     ```

     Without any of these, the API returns `404`. Clients send nothing extra.

**You do (contract-based gear):** mark the contract method, repeat the level with `gear` on its REST projection method, and mark the gear's `impl` method as in step 2. Routes, handlers and the REST client are generated.

```rust
#[toolkit::contract(gear = "authz-resolver", version = "v1")]
pub trait AuthZResolverApi: Send + Sync {
    #[toolkit::maturity(alpha)]                              // gear taken from the contract
    async fn explain(&self, ctx: PlatformSecurityContext, req: ExplainRequest)
        -> Result<ExplainResponse, CanonicalError> { /* default body */ }
}

#[toolkit::rest_contract(base_path = "/authz-resolver/v1")]
pub trait AuthZResolverApiRest: AuthZResolverApi {
    #[post("/explain")]
    #[toolkit::maturity(alpha, gear = "authz-resolver")]
    async fn explain(&self, ctx: PlatformSecurityContext, req: ExplainRequest)
        -> Result<ExplainResponse, CanonicalError>;
}
```

For a whole new contract major, set the level once on the contract: `#[toolkit::contract(gear = "billing", version = "v3", maturity = "alpha")]`.

**Done automatically:**
- Without `--cfg gears_alpha_api`, the method, DTOs, `impl`, route and handler are not compiled, and the binary is the same as before. In-process Rust calls are possible only in builds with the `cfg`.
- OpenAPI gets `x-stability-level: alpha` and the banner `**Alpha.** Can change or disappear in any release.` Rust docs get `**Maturity: Alpha.**` and show the `cfg` on docs.rs. The `.proto` file gets a comment.
- The route returns `404` until a deployment enables it. Once served, every response carries `Gears-API-Level: alpha`.
- `oasdiff` lets the addition through, and every later Alpha break too. The `rest_contract` coverage test checks that the projection level matches the contract.
- `cargo-semver-checks` does not see Alpha items. release-plz proposes the bump from the `feat:` commit: `0.0.5 → 0.0.6`, `0.1.2 → 0.1.3`, `1.2.3 → 1.3.0`.
- No version limit: Alpha is allowed in any crate version, including `0.0.z`. Nothing checks or blocks it, today or later.

### 2.6 Add a new Beta API (Rust or REST)

> **Not available yet.** The attributes, the builder method, the `cfg` and the `api:` configuration in this chapter need the ToolKit work in [section 4.1](#41-toolkit). Until it lands, do not write them: the code will not compile. Every REST operation is checked as it is today ([What applies today](#what-applies-today)).

**Why and when.** Beta is optional. It makes sense when an API's shape is settled but not yet proven in production, and you want integrators to build on it now. Beta is a frozen preview, likely replaced by a Stable contract in the next major. It is recommended from **Incubating** on; in a **Sandbox** gear it adds little, yet a gear owner can try it to learn how it works.

What it gives you as the gear developer:
- **Integrators can depend on it.** It never changes in place, so vendors can build real integrations without chasing changes.
- **No permanent promise yet.** Unlike Stable, you can still remove it in the next breaking crate release (chapter 2.8), or replace it with a different Stable contract.
- **Deployments decide.** It is compiled for everyone but served only where the deployment opts in, so production exposure stays a deliberate choice.

When it does not make sense: if the shape may still change, use Alpha (chapter 2.5). If you are ready to keep it for the whole contract major, make it Stable. A new API usually starts as Alpha and is promoted to Beta (chapter 2.9). Add it directly as Beta only when the evidence below already exists.

Beta code is always compiled and covered by Cargo SemVer, so only the Rust method and the REST endpoint carry a marker. The `impl`, DTOs, handler and route registration stay as they are ([ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md#7-introduce-a-new-alpha-or-beta-api)).

**What you annotate:**

| Part | Marker |
|---|---|
| Rust SDK trait method | `#[toolkit::maturity(beta)]` + a default body |
| REST endpoint, hand-written | `.maturity(ApiMaturity::Beta)` on the `OperationBuilder` |
| REST endpoint, `#[toolkit::rest_contract]` method | `#[toolkit::maturity(beta)]` |
| Gear's `impl` method, DTOs, axum handler, route registration | nothing |

**You do (hand-written gear, for example `file-parser`):**

1. Any crate version works, including `0.0.z`, so you can try Beta in a Sandbox gear. In `0.0.z`, consumers get each fix only by moving to the next snapshot.
2. Check the evidence for Beta ([ADR 0007](../docs/adrs/versioning/0007-api-maturity-levels.md#promotion)): reference docs describe the API and list known gaps, consumer contract tests exist, and the owner accepts that it is frozen. Without it, add the API as Alpha.
3. Add the Rust method to the SDK trait, with a default body so other implementors keep compiling. Only the method is marked:

   ```rust
   // file-parser-sdk/src/client.rs
   #[async_trait]
   pub trait FileParserClientV1: Send + Sync {
       async fn parse_local(&self, /* … */) -> Result<ParsedDocument, FileParserError>; // Stable, unchanged

       #[toolkit::maturity(beta)]
       async fn parse_batch(&self, ctx: &SecurityContext, req: ParseBatchRequest)
           -> Result<ParseBatchResponse, FileParserError> {
           /* default body: report the operation as unimplemented */
       }
   }

   pub struct ParseBatchRequest { /* … */ }           // no marker
   ```

4. Implement it in the gear as any other method. No marker.
5. Add the REST endpoint next to the Stable ones and set the level on the `OperationBuilder`. The handler stays in `handlers.rs`:

   ```rust
   // file-parser/src/api/rest/routes.rs
   pub fn register_routes(mut router: Router, openapi: &dyn OpenApiRegistry, /* … */) -> Router {
       // … existing Stable routes, unchanged …

       router = OperationBuilder::post("/file-parser/v1/parse-batch")
           .operation_id("file_parser.parse_batch")
           .maturity(ApiMaturity::Beta)
           .summary("Parse several files in one call")
           .authenticated()
           .handler(handlers::parse_batch)
           .json_request::<ParseBatchRequest>(openapi, "Files to parse")
           .json_response_with_schema::<ParseBatchResponse>(openapi, StatusCode::OK, "Parsed files")
           .standard_errors(openapi)
           .register(router, openapi);
       router
   }
   ```

6. Run `make openapi` (or `make openapi GEAR=<gear>`, faster) and commit `docs/api/api.json`. CI's API Contracts job regenerates the document and fails if the committed copy differs. Commit the change with `feat:`.
7. Check the result as section 3 describes.
8. To try it, say which Beta APIs the deployment serves, in the gear's `config` section ([ADR 0011](../docs/adrs/versioning/0011-api-non-stable-access.md)). No build flag is needed: Beta code is always compiled. Pick one of the options; the most specific wins (operation, then contract, then gear):

   ```yaml
   gears:
     file-parser:
       config:
         api:
           operations:                         # option 1: one operation
             file_parser.parse_batch: beta
           # contracts:                        # option 2: a whole contract major
           #   v2: beta
           # maturity: beta                    # option 3: every Beta API of the gear
   ```

   Without any of these, the API returns `404`. Clients send nothing extra.

**You do (contract-based gear):** mark the contract method and repeat the level on its REST projection method. The `impl` stays unmarked. Routes, handlers and the REST client are generated.

```rust
#[toolkit::contract(gear = "authz-resolver", version = "v1")]
pub trait AuthZResolverApi: Send + Sync {
    #[toolkit::maturity(beta)]
    async fn explain(&self, ctx: PlatformSecurityContext, req: ExplainRequest)
        -> Result<ExplainResponse, CanonicalError> { /* default body */ }
}

#[toolkit::rest_contract(base_path = "/authz-resolver/v1")]
pub trait AuthZResolverApiRest: AuthZResolverApi {
    #[post("/explain")]
    #[toolkit::maturity(beta)]
    async fn explain(&self, ctx: PlatformSecurityContext, req: ExplainRequest)
        -> Result<ExplainResponse, CanonicalError>;
}
```

For a whole new contract major, set the level once on the contract: `#[toolkit::contract(gear = "billing", version = "v3", maturity = "beta")]`.

**Done automatically:**
- The method is compiled in every build and covered by Cargo SemVer. Any gear in the process can call it, because the deployment configuration gates only REST and gRPC.
- OpenAPI gets `x-stability-level: beta` and the banner `**Beta.** Does not change in place; likely replaced by a Stable contract in the next major.` Rust docs get `**Maturity: Beta.**`. The `.proto` file gets a comment.
- The route returns `404` until a deployment enables it. Once served, every response carries `Gears-API-Level: beta`.
- `oasdiff` lets the addition through, and from then on fails any in-place break of it. The `rest_contract` coverage test checks that the projection level matches the contract.
- `cargo-semver-checks` checks it like any public item. release-plz proposes the bump from the `feat:` commit: `0.0.5 → 0.0.6`, `0.1.2 → 0.1.3` or `1.2.3 → 1.3.0`.
- No version limit: Beta is allowed in any crate version, including `0.0.z`. Nothing checks or blocks it, today or later.

### 2.7 Change an Alpha API (Rust or REST)

> **Not available yet.** The attributes, the builder method, the `cfg` and the `api:` configuration in this chapter need the ToolKit work in [section 4.1](#41-toolkit). Until it lands, do not write them: the code will not compile. Every REST operation is checked as it is today ([What applies today](#what-applies-today)).

**You do:**
- Change or remove it. Alpha has no guarantees.
- Commit with `fix:` or `feat:`, without the breaking marker. An Alpha break is not a crate break, and the marker would force a needless major.
- If the change touches REST (a route, a request or response type, a description): Run `make openapi` (or `make openapi GEAR=<gear>`, faster) and commit `docs/api/api.json`. CI's API Contracts job regenerates the document and fails if the committed copy differs.

**Done automatically:**
- `cargo-semver-checks` does not see Alpha items, and `oasdiff` lets Alpha breaks through.
- release-plz proposes `0.0.5 → 0.0.6`, `0.1.2 → 0.1.3`, or `1.2.3 → 1.2.4` (`fix:`) / `1.3.0` (`feat:`), and lists the change in the changelog.

### 2.8 Change or remove a Beta API (Rust or REST)

> **Not available yet.** The attributes, the builder method, the `cfg` and the `api:` configuration in this chapter need the ToolKit work in [section 4.1](#41-toolkit). Until it lands, do not write them: the code will not compile. Every REST operation is checked as it is today ([What applies today](#what-applies-today)).

Applies to **Incubating** and **Graduated** gears, and to an API a **Sandbox** gear chose to mark Beta. Unlevelled Sandbox APIs change freely (chapter 2 intro).

**You do:**
- Never change a Beta API in place. Put the change in a new Alpha operation, or in an Alpha contract major, next to the Beta one (chapter 2.5).
- Remove a Beta item only in a breaking release of the crate, preferably the planned major. Mark the commit with `!` and add the `breaking-api-acknowledged` label to the PR. Deployments can stop serving it earlier through configuration.

**Done automatically:**
- `oasdiff` fails any in-place Beta break, even with the label. It allows a removal only with the label.
- `cargo-semver-checks` detects the removed Rust item, and release-plz proposes `0.0.5 → 0.0.6`, `0.1.2 → 0.2.0` or `1.2.3 → 2.0.0`.

### 2.9 Promote an API to Beta or Stable

> **Not available yet.** The attributes, the builder method, the `cfg` and the `api:` configuration in this chapter need the ToolKit work in [section 4.1](#41-toolkit). Until it lands, do not write them: the code will not compile. Every REST operation is checked as it is today ([What applies today](#what-applies-today)).

**You do:**
- Change the level in every place chapter 2.5 or 2.6 marked: `#[toolkit::maturity(..)]` (set `beta`, or remove it for Stable), the contract's `maturity` argument, and `.maturity(..)` on the `OperationBuilder`. From Alpha, also drop the `gear` argument, the Alpha module and the `#[cfg]` on the registration call. Nothing else changes: not the path, the trait name or the `operationId` ([ADR 0007](../docs/adrs/versioning/0007-api-maturity-levels.md), [ADR 0008](../docs/adrs/versioning/0008-api-version-identifier.md)).
- Promoting to Stable needs the crate at `≥ 0.1.0`, in a gear of any level. Promoting to Beta works in any version.
- Beta → Stable also needs the evidence of [ADR 0007](../docs/adrs/versioning/0007-api-maturity-levels.md#promotion): at least one consumer outside the owning team has integrated, known gaps are closed or declared out of scope, and the markers pass the checks of ADR 0010. Alpha → Beta needs the evidence listed in chapter 2.6.
- Run `make openapi` (or `make openapi GEAR=<gear>`, faster) and commit `docs/api/api.json`. CI's API Contracts job regenerates the document and fails if the committed copy differs. Commit with `feat:`.

**Done automatically:**
- The markers, banners and header follow the new level. A Stable operation sends no `Gears-API-Level` and is served by default.
- An Alpha item promoted to Beta or Stable now compiles without the `cfg`. That is a Rust addition, so release-plz proposes `0.1.2 → 0.1.3` or `1.2.3 → 1.3.0`.
- `oasdiff` allows a higher level and applies the stricter rules from then on. It always fails a lower level (`api-stability-decreased`).
- Clients change nothing.

### 2.10 Change a GTS schema

**You do:**
- Change a `v0~` schema in place if needed. A `v0.N~` minor is immutable: the next contiguous minor can change shape.
- Change a `v1~` schema compatibly only. For a break, register a new major identifier (`v2~`) and migrate references. No Stable schema or Stable API may refer to a `v0~` one ([ADR 0013](../docs/adrs/versioning/0013-gts-maturity.md)).

**Done automatically:**
- Types Registry checks compatibility.
- release-plz cannot see a schema, so **FUTURE: `cargo gears`** raises the bump to `0.0.5 → 0.0.6`, `0.1.2 → 0.1.3` or `1.2.3 → 1.3.0`.

### 2.11 Add a database migration

If the changed code adds any database migration, the release bumps at least the minor version. In `0.0.z`, where every release is its own line, it takes the next snapshot. A patch of a `0.y.z` or `x.y.z` crate never includes a migration. ([ADR 0016](../docs/adrs/versioning/0016-db-migration-versioning.md))

**You do:**
1. **Classify it.**
   - **Light:** drop-in. The previous release still works, and the upgrade runs quickly at start-up with no manual step and no prerequisite.
   - **Heavy:** compatible, but the upgrade may take a long time on a large data volume, needs a manual step, or needs a prerequisite: it rebuilds or locks a table that grows with customer data, needs `pt-osc` or `gh-ost`, runs a long backfill, or needs a new extension, database version or privilege.
   - **Contract:** the previous release no longer works, for example a drop, a rename or a `NOT NULL` on existing data.
2. **Declare the class** in the migration file. **FUTURE:** ToolKit adds a `MigrationClass` trait next to sea-orm's `MigrationTrait` ([ADR 0016](../docs/adrs/versioning/0016-db-migration-versioning.md)). Implement it on the same `Migration` struct; a migration without it counts as Contract:

   ```rust
   // src/migrations/m20261218_000003_add_invoice_note.rs
   #[derive(DeriveMigrationName)]
   pub(super) struct Migration;

   #[async_trait::async_trait]
   impl MigrationTrait for Migration {
       async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> { /* … */ }
   }

   impl MigrationClass for Migration {
       const CLASS: Class = Class::Light;   // or Class::Heavy, Class::Contract
   }
   ```

   Until ToolKit has it, state the class in the PR description and in the `Schema:` changelog line (step 3).
3. **Add the changelog line:** `Schema: light | heavy (impact; requires) | contract (upgrade from >= X.Y.Z)`. For Heavy, the impact says how long it may take on a large data volume, and `requires` names any manual step or prerequisite. In a **Sandbox** gear or a `0.0.z` crate, say if a fresh database is required.
4. **For Contract**, ship three releases: expand (a minor), then stop using the old shape (a minor), then contract (a major in `x.y.z`, a minor in `0.y.z`). The contract release names the stop-use release as its upgrade floor and carries the breaking-change marker (`!` or `BREAKING CHANGE:`). In a **Sandbox** gear at any crate version, and in any `0.0.z` crate, the split is optional: ship the release with its usual bump and say if a fresh database is required.
5. **Never edit a shipped migration** in an **Incubating** or **Graduated** gear. A **Sandbox** gear at any crate version, and any `0.0.z` crate, may squash or reset its migrations.

**Done automatically:**
- **FUTURE: `cargo gears`** raises the bump:
  - `0.0.z`: the next snapshot.
  - `0.y.z`: any migration takes the next minor (`0.1.2 → 0.2.0`).
  - `x.y.z`: Light or Heavy takes a minor (`1.2.3 → 1.3.0`). Contract takes a major (`1.2.3 → 2.0.0`), best in the planned major.
- **FUTURE: `cargo gears`** fails a release that adds a migration in a patch, lacks a matching `Schema:` line, changes a shipped migration, or has a Contract migration without the breaking-change marker.

**Until `cargo gears` exists:** release-plz cannot see a migration. For a `fix:` commit, and for a `feat:` commit in `0.y.z`, it proposes a patch, which the rule above forbids. Nothing raises it, so two people do:
- **You:** write `Schema: <class>` in the PR description and say that the release needs at least a minor.
- **Whoever merges the release PR:** for each crate with a new file under `migrations/`, check the proposed version. If it is a patch, run `release-plz set-version <crate>@<next minor>` in the release PR before merging ([RELEASING.md](../docs/RELEASING.md)).
- Do not mark a Light or Heavy migration with `!`. It would list a compatible change as breaking in the changelog.

### 2.12 Ship a fix to an older line

**You do:**
1. Merge the fix on `main`.
2. Check the support entries in `gear.gdl`. Only an LTS line gets a backport ([ADR 0014](../docs/adrs/versioning/0014-release-line-support.md)).
3. Cut `release/<gear>-<line>.x` (for example `release/gear-1.x`, or `release/gear-0.7.x` for a `0.7` line) from the verified release commit if it does not exist yet. Cherry-pick the fix and publish a patch ([ADR 0015](../docs/adrs/versioning/0015-branching-backports.md)).
4. A `0.0.z` crate has no maintenance line. Ship the next snapshot instead.

**Done automatically:**
- **FUTURE: `cargo gears`** fails the backport if it needs more than a patch, which means it includes a migration or a break.

### 2.13 Promote the gear to a new project level

The full procedure and the obligations of the target level are in [docs/MATURITY.md](../docs/MATURITY.md#4-transitions). The versioning steps are:

**You do:**
1. Open a pull request that changes the level in `gear.gdl` and shows, with evidence, that the gear meets the target level ([docs/MATURITY.md](../docs/MATURITY.md#41-how-a-gear-is-promoted), [ADR 0001](../docs/adrs/versioning/0001-project-maturity-levels.md), [ADR 0002](../docs/adrs/versioning/0002-maturity-names.md)).
2. The Gears Steering Committee reviews it. The level changes when they approve and the pull request is merged.
3. **From Sandbox to Incubating:** in the same pull request or before it, mark every API that is not ready as Alpha or Beta. After promotion, an API without an Alpha or Beta marker is Stable, so its crate needs `≥ 0.1.0`. A published crate still on `0.0.z` with such an API moves to `0.1.0`, or marks that API Alpha or Beta.
4. **From Sandbox to Incubating:** squash or reset the migrations before the promotion if you need to. From the first release after it, a shipped migration is never edited, and a Contract change takes three releases with an upgrade floor (chapter 2.11).
5. Optionally take the recommended version (`0.0.9 → 0.1.0` for **Incubating**, `0.9.3 → 1.0.0` for **Graduated**). `1.0.0` follows the planned-major steps of chapter 2.3. `0.1.0` is an ordinary version change.

**Done automatically:**
- Promotion does not itself change a version. The `≥ 0.1.0` rule of step 3 applies to the promoted gear's crates, as ADR 0005 requires ([ADR 0005](../docs/adrs/versioning/0005-maturity-version-constraints.md)).
- **FUTURE:** from Sandbox to Incubating, ToolKit stops emitting the Sandbox markers and emits each API's declared level. From then on, `oasdiff` and `cargo gears` apply the level rules.

### 2.14 Rules that always apply

- If the changed code adds any database migration, the release bumps at least the minor version. In `0.0.z` it takes the next snapshot. A patch of a `0.y.z` or `x.y.z` crate never includes a migration.
- A Beta contract never changes in place, and a Stable contract never breaks within its major. This holds in **Incubating** and **Graduated** gears, and for any API a **Sandbox** gear marks Beta or Stable.
- A published crate with a Stable API needs `≥ 0.1.0`. In **Incubating** and **Graduated** gears an unmarked API is Stable. Alpha and Beta work in any version.
- A new Alpha or Beta API carries its marker in code: on the SDK trait method and on the REST route, and for Alpha also on the `impl`, DTOs and handler (chapters 2.5 and 2.6). An API without a marker is Stable, or unlevelled in a Sandbox gear.
- A fix for an LTS line goes to `main` first.
- A shipped migration is never edited, renamed or deleted, except in **Sandbox** gears and `0.0.z` crates.
- Breaking changes are best grouped into a planned major.
- No tool ever lowers a bump below what Cargo requires.

## 3. How to check your change and your PR

Run these before you push, and read the same answers on the PR. Together they tell you which version each crate will get and whether the change is backward compatible.

### 3.1 Before you push

**FUTURE: one command.** `cargo gears check release` runs every check below for the crates changed since their last release. For each crate it prints the version and the reasons for it:

```text
$ cargo gears check release
cf-gears-billing-sdk  1.4.2 → 2.0.0   (release-plz proposes 1.5.0; raised)
  Rust     breaking     cargo-semver-checks: method `PaymentApiV2::refund` removed
  REST     compatible   oasdiff: added POST /billing/v2/payments/split (alpha)
  API      ok           highest level Stable; needs ≥ 0.1.0
  DB       contract     m20261201_drop_legacy_status: Contract → major; upgrade floor ≥ 1.4.0
  GTS      compatible   gts.x.billing.payment.v1~ changed; Types Registry: compatible
  Result   NOT backward compatible → 2.0.0 (a Contract migration needs a major)

cf-gears-file-parser  0.3.1 → 0.3.2   (release-plz proposes 0.3.2)
  Rust     compatible   cargo-semver-checks: no change in the public API
  REST     compatible   no change
  DB       none
  GTS      none
  Result   backward compatible → 0.3.2
```

Every line reuses a tool that already exists, so the command is feasible:
- **Version:** release-plz's proposal from conventional commits, raised by the rules in [section 4.2](#42-cargo-gears).
- **Rust:** `cargo-semver-checks` against the last published version.
- **REST:** `oasdiff` on the generated OpenAPI document, limited to the gear's paths, with Alpha and Sandbox breaks shown but not counted.
- **API:** the levels in rustdoc JSON (`ApiMaturity`, `ContractMaturity`) against the crate version (ADR 0005).
- **DB:** the migration files changed since the baseline and their `MigrationClass`.
- **GTS:** the changed GTS types (as `gts-analyze` finds them), with the result of the Types Registry check.

Two checks need extra work before the command can run them on a laptop. **REST:** comparing APIs needs a fresh `docs/api/api.json`, and `make openapi` builds and starts the example server to produce it, which takes minutes. **GTS:** the compatibility verdict comes from the Types Registry check, which today runs only in CI. Section 5 lists both.

**Until then, run the tools one by one:**

| Question | Command | What to look for |
|---|---|---|
| Which version will the crate get? | Start from a clean worktree (`git status --porcelain` prints nothing; commit or stash first). Run `release-plz update --package <crate>`, then `git diff -- '**/Cargo.toml' '**/CHANGELOG.md' Cargo.lock`. Undo only the preview with `git restore -- '**/Cargo.toml' '**/CHANGELOG.md' Cargo.lock` | The proposed version and the changelog entry from your commits |
| Did I break the Rust API? | `cargo semver-checks check-release --package <crate>` | It compares with the last published version and names the bump it requires. Alpha items are not checked |
| Did I break the REST API? | `make openapi`, then `git show origin/main:docs/api/api.json > /tmp/api.base.json` and `oasdiff breaking /tmp/api.base.json docs/api/api.json` | No output means no break. Changes to Alpha operations are not reported |
| Does it build with and without Alpha? | `cargo check --package <crate>` and `RUSTFLAGS='--cfg gears_alpha_api="<gear>"' cargo check --package <crate>` | Both pass. A failure without the `cfg` means an Alpha item is used from unmarked code |
| Did I add or change a migration? | `git diff --stat origin/main -- '**/migrations/**'` | Any new file means at least a minor, or the next snapshot in `0.0.z` (chapter 2.11). Any change to a shipped file is an error, except in a **Sandbox** gear or a `0.0.z` crate |
| Did I change a GTS schema? | `cargo run --release -p gts-analyze -- <gear-dir>` lists the GTS types the gear defines (`#[gts_type_schema]`, `struct_to_gts_schema!`, `*.schema.json`). Compare it with your diff | A changed type means at least a patch in `0.y.z` or a minor in `x.y.z` (chapter 2.10). Types Registry checks compatibility in CI |

### 3.2 On the pull request

- **API Contracts** job: its summary says whether `docs/api/api.json` is up to date and lists every `oasdiff` break. It fails on a Stable or Beta break, unless the break is a Beta removal and the PR has the `breaking-api-acknowledged` label.
- **FUTURE: `cargo gears` report**: one line per changed crate with current, proposed and final version and the reasons. Only rule violations fail the PR ([section 4.2](#42-cargo-gears)), for example an API without an Alpha or Beta marker in an **Incubating** or **Graduated** gear (it is Stable by default) in a `0.0.z` crate, or an edited released migration.
- **Release PR**, opened by release-plz after the merge: it lists the next version and changelog of each crate. When `cargo gears` raised a version, its commit on the release PR says why. This is the version that will be published.

### 3.3 Is the change backward compatible?

It is backward compatible when all of these hold:
- `cargo-semver-checks` reports no break.
- `oasdiff` reports no break in a Stable or Beta operation.
- No migration is of class Contract. A Heavy migration is compatible but needs the impact in the release notes.

Then the final version is a patch or minor in `x.y.z` (`1.2.3 → 1.2.4` or `1.3.0`), and a patch in `0.y.z` (`0.1.2 → 0.1.3`).

Two cases look different and are still fine:
- In `0.y.z`, a migration raises the version to the next minor (`0.1.2 → 0.2.0`). Cargo treats that as a new line, so users must update their requirement, even though the code is compatible. A compatible GTS change takes only a patch there (`0.1.2 → 0.1.3`).
- In `0.0.z`, every release is its own line. Compatibility is not promised.

If it is not backward compatible, the final version is a major in `x.y.z` (`1.2.3 → 2.0.0`) or a minor in `0.y.z` (`0.1.2 → 0.2.0`). Follow chapter 2.3, 2.4, 2.8 or 2.11. Changes to Alpha APIs never count, because only builds that opt in see them.

## 4. Planned work needed to support the process (this section to be converted to tasks once document approved and merged)

Until an item is done, reviewers apply its rule by hand. Items marked **FUTURE** in this page point here.

### 4.1 ToolKit

- [ ] `maturity` argument on `#[toolkit::contract]`, and the `#[toolkit::maturity(..)]` attribute for contract methods, plain SDK traits, `impl` methods, DTOs, modules and `rest_contract` methods, with `gear = "…"` for Alpha outside a contract ([ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md)).
- [ ] `ApiMaturity`, `ContractMaturity` and `OperationBuilder::maturity` ([ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md)).
- [ ] OpenAPI markers: `x-stability-level`, `x-gear-maturity` on every operation, description banners, and the Rust doc and `.proto` banners ([ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md)).
- [ ] The `Gears-API-Level` response header and `gears-api-level` gRPC metadata, listed in `Access-Control-Expose-Headers` ([ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md#5-response-header)).
- [ ] Read the project level from `gear.gdl` at build time and emit `x-gear-maturity` on every operation of every gear. For every unlevelled API of a Sandbox gear, also emit `x-stability-level: alpha`, the Sandbox banner and `Gears-API-Level: sandbox` for every unlevelled API of a Sandbox gear ([ADR 0007](../docs/adrs/versioning/0007-api-maturity-levels.md)).
- [ ] Keyed `cfg` emission (`gears_alpha_api`), the per-gear `api` deployment configuration with start-up validation, and route gating with `404` ([ADR 0011](../docs/adrs/versioning/0011-api-non-stable-access.md)).
- [ ] `#[toolkit::deprecated(since, date, note, sunset, link)]`, an `OperationBuilder` deprecation setting, `deprecated: true` in OpenAPI, `option deprecated` in `.proto`, and the `Deprecation`, `Link` and `Sunset` headers ([ADR 0012](../docs/adrs/versioning/0012-api-deprecation-removal.md)).
- [ ] Reject a contract `version` other than `v<N>` in `#[toolkit::contract]` ([ADR 0008](../docs/adrs/versioning/0008-api-version-identifier.md)).
- [ ] `rest_contract` coverage test: fail when a projection method's level differs from its base method ([ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md#7-introduce-a-new-alpha-or-beta-api)).
- [ ] Migrations: `MigrationClass`, the `class` column in the history table, the start-up compatibility guard, and the per-gear migration lock ([ADR 0016](../docs/adrs/versioning/0016-db-migration-versioning.md)).

### 4.2 cargo gears

- [ ] `cargo gears check maturity-versions`: fail a crate whose version cannot carry its highest API level. Skip the unlevelled APIs of Sandbox gears ([ADR 0005](../docs/adrs/versioning/0005-maturity-version-constraints.md)).
- [ ] Write the `cargo gears` design, in the tool's own repository: the checks listed here, the rule that it may raise a bump or fail a release but never goes below what Cargo requires, where each fact comes from (`cargo metadata`, the release-plz PR, `oasdiff`, rustdoc JSON, `gear.gdl`), and where it runs.
- [ ] `cargo gears check release`: the one command from section 3.1. It runs all the checks above and prints, per crate, the current, proposed and final version with the Rust, REST, API, DB and GTS reasons.
- [ ] The bump floor for GTS changes and migrations, and the release-PR step that commits a raised version ([ADR 0013](../docs/adrs/versioning/0013-gts-maturity.md), [ADR 0016](../docs/adrs/versioning/0016-db-migration-versioning.md)).
- [ ] Migration checks: no migration in a patch, no edit to a shipped migration (Sandbox gears and `0.0.z` crates are exempt, by the level in `gear.gdl`), a `Schema:` changelog line that matches the classes, and the breaking-change marker on a Contract migration ([ADR 0016](../docs/adrs/versioning/0016-db-migration-versioning.md)).
- [ ] Planned-major warning, and the failure for a break on a maintenance branch ([ADR 0004](../docs/adrs/versioning/0004-crate-versions.md), [ADR 0015](../docs/adrs/versioning/0015-branching-backports.md)).
- [ ] Read each gear's project level from `gear.gdl`, so an API without a marker counts as Stable in Incubating and Graduated gears and as unlevelled in Sandbox gears ([ADR 0007](../docs/adrs/versioning/0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating)).
- [ ] REST per crate: map OpenAPI paths to the gear that owns them, so `oasdiff` results are reported per crate.
- [ ] GTS locally: run the Types Registry compatibility check outside CI, or reuse `gts-analyze` to list changed types.

### 4.3 CI

- [ ] `api_contracts.yml`: apply the levels. Alpha and unlevelled Sandbox breaks pass. An in-place Beta break fails even with the label. A Beta removal passes only with `breaking-api-acknowledged`. `api-stability-decreased` always fails ([ADR 0009](../docs/adrs/versioning/0009-api-compatibility.md)).
- [ ] Build the workspace once without and once with `--cfg gears_alpha_api="all"`, and declare the `cfg` in `check-cfg` ([ADR 0011](../docs/adrs/versioning/0011-api-non-stable-access.md)).
- [ ] Run `cargo gears` on pull requests, on the release PR, and before publishing ([section 4.2](#42-cargo-gears)).
- [ ] Add `--cfg gears_alpha_api` to `[package.metadata.docs.rs]` of publishable SDK crates, so docs.rs shows Alpha items ([ADR 0011](../docs/adrs/versioning/0011-api-non-stable-access.md)).
- [ ] Set `api.maturity: alpha` in the e2e and dev configurations ([ADR 0011](../docs/adrs/versioning/0011-api-non-stable-access.md)).

### 4.4 Gearbox and gear.gdl

- [ ] Add support entries to the GDL schema: package, line, LTS flag, bug-fix end date, security end date and owner ([ADR 0014](../docs/adrs/versioning/0014-release-line-support.md)).
- [ ] Generate the public support table in the docs from `gear.gdl`, and link to it from each published crate README.
- [ ] Align the GDL `maturity` field with the project levels: Gearbox accepts `sandbox`, `incubating` and `graduated`, and every `gear.gdl` is migrated from today's `experimental` and `preview` after its gear is classified by its actual audience ([ADR 0002](../docs/adrs/versioning/0002-maturity-names.md), [docs/MATURITY.md](../docs/MATURITY.md)).
- [ ] Define the GDL field that records a gear's retirement ([docs/MATURITY.md](../docs/MATURITY.md#45-retirement)).

### 4.5 Process and docs

- [ ] Mark the contracts of every Incubating or Graduated gear on `0.0.z` as Alpha, or move the crate to `0.1.0`, before `maturity-versions` is enabled ([ADR 0005](../docs/adrs/versioning/0005-maturity-version-constraints.md)).
- [ ] Verify on the first planned major that release-plz releases a version set with `set-version` or by hand without bumping it again, and how it numbers the next pre-release (chapter 2.3).
- [ ] Decide whether in-process Rust calls to Beta methods should be gated by the deployment configuration, as REST and gRPC are (chapter 2.6).
- [ ] Move existing README support tables into `gear.gdl`.
- [ ] When ToolKit implements the maturity markers (section 4.1), move the "what you annotate" tables, wiring steps and code examples of chapters 2.5–2.8 into a new `docs/toolkit_unified_system/17_api_maturity_levels.md`, with a row in its task routing table. Back the examples with a compiled example gear under `examples/toolkit/`. Keep only the when, why, version bump and checks in chapters 2.5–2.8, and reduce §7 of [ADR 0010](../docs/adrs/versioning/0010-api-maturity-markers.md) to a link.
- [ ] Make the versioning policy easy for AI assistants to find. Add rules to the root `AGENTS.md` (outside the managed block): open this page when changing a crate version, a public Rust, REST or gRPC contract, an API maturity marker, a database migration, a GTS schema, a deprecation or a release, and open [docs/MATURITY.md](../docs/MATURITY.md) when creating a gear or changing its level. Import `AGENTS.md` into `CLAUDE.md` (`@AGENTS.md`) so Claude Code loads the same rules. Put a short rules summary at the top of this page, so that most questions are answered without reading section 2.
