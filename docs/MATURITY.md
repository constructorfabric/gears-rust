---
description: "Gear maturity: the three project levels, the obligations of each, and how a gear moves between them."
status: proposed
---

# Gear maturity

## Table of contents

<!-- toc -->

- [1. Overview](#1-overview)
- [2. Levels](#2-levels)
- [3. Obligations](#3-obligations)
- [4. Transitions](#4-transitions)
  - [4.1 How a gear is promoted](#41-how-a-gear-is-promoted)
  - [4.2 New gear → Sandbox](#42-new-gear--sandbox)
  - [4.3 Sandbox → Incubating](#43-sandbox--incubating)
  - [4.4 Incubating → Graduated](#44-incubating--graduated)
  - [4.5 Retirement](#45-retirement)

<!-- /toc -->

## 1. Overview

Every gear has one maturity level: **Sandbox**, **Incubating** or **Graduated**. The level tells consumers what the author commits to and what they can rely on. It tells contributors and reviewers which rules apply to a change.

- The level is recorded once for the whole gear, in `gear.gdl` ([ADR 0001](adrs/versioning/0001-project-maturity-levels.md)).
- The names, their meaning and the promotion principle (evidence and a vote, never age, releases or downloads) come from CNCF ([ADR 0002](adrs/versioning/0002-maturity-names.md)).
- The level describes the gear. It is not a crate version and not an API level. Versions, API levels (Alpha, Beta, Stable) and releases are in [guidelines/VERSIONING.md](../guidelines/VERSIONING.md), and every decision is in the ADRs in [docs/adrs/versioning/](adrs/versioning/).



## 2. Levels

| Level | CNCF meaning | Who uses the gear ([ADR 0001](adrs/versioning/0001-project-maturity-levels.md)) | Recommended crate versions ([ADR 0005](adrs/versioning/0005-maturity-version-constraints.md)) |
|---|---|---|---|
| **Sandbox** | Explore | Only the developing team or its vendor, or nobody yet | `0.0.x` |
| **Incubating** | Integrate | Other vendors, typically through work with Steering Committee members | `0.x.y` |
| **Graduated** | Depend on | Teams outside the initial group, adopting it on their own from public documentation and documented contracts | `x.y.z` (`≥ 1.0`) |

- **For a gear, the version does not set the level.** The recommended versions are not enforced. A Sandbox gear may publish any version, including `1.0`, and a Graduated gear may keep a `0.y` SDK. Only one version rule is mandatory: a published crate with a Stable API needs `≥ 0.1.0`, at any project level. In an Incubating or Graduated gear an API with no Alpha or Beta marker is Stable by default, so it is covered. Alpha, Beta and the unlevelled APIs of a Sandbox gear fit any version ([ADR 0005](adrs/versioning/0005-maturity-version-constraints.md)).
- **The level is not an API level.** A Graduated gear can carry a new Alpha API, and its crate can publish `2.0.0-alpha.1`. alpha, beta and rc in a version are build stages, not levels ([ADR 0002](adrs/versioning/0002-maturity-names.md), [ADR 0004](adrs/versioning/0004-crate-versions.md)).
- **Publishing a crate never changes the level.** Neither does starting a new release line ([ADR 0001](adrs/versioning/0001-project-maturity-levels.md)).
- **Retirement is not a level.** It is a separate lifecycle fact (§4.5).
- **`implementation`** in `gear.gdl` (`design`, `in-progress`, `done`) is independent of the level. It shows how much of the specification is built; the level shows how widely the built part is adopted.
- **A plugin** has its own `gear.gdl` and its own level.
- **ToolKit libraries** (`libs/**`) are not gears and have no `gear.gdl`. Their level follows their crate version: `0.0.x` is Sandbox, `0.x.y` Incubating and `x.y.z` Graduated ([ADR 0002](adrs/versioning/0002-maturity-names.md)). This is the only place where a version implies a level.
- **Unstable features** are shipped as Alpha or Beta APIs at any level. See [VERSIONING 2.5](../guidelines/VERSIONING.md#25-add-a-new-alpha-api-rust-or-rest) and [2.6](../guidelines/VERSIONING.md#26-add-a-new-beta-api-rust-or-rest).

## 3. Obligations

Rows that cite an ADR are decided there. The other rows are defined here. Each row also points to the chapter of [guidelines/VERSIONING.md](../guidelines/VERSIONING.md) that tells a developer what to do.

| Obligation | **Sandbox** | **Incubating** | **Graduated** | References |
|---|---|---|---|---|
| What the author commits to | Explore. No promise: the author may change or drop anything, and says so in the changelog | Integrate. The author keeps each API's promise per its level, keeps data upgradable, and supports the vendors integrating it | Depend on. The author treats the gear as a product: stable contracts, deprecation before removal, and fixes for the supported lines | ADR [0001](adrs/versioning/0001-project-maturity-levels.md), [0002](adrs/versioning/0002-maturity-names.md); [VERSIONING 1.1](../guidelines/VERSIONING.md#11-maturity) |
| Recommended crate versions | `0.0.x` | `0.x.y` | `x.y.z` (`≥ 1.0`) | ADR [0005](adrs/versioning/0005-maturity-version-constraints.md); [VERSIONING 1.3](../guidelines/VERSIONING.md#13-crates-versioning) |
| API levels | Recommended: none. Unlevelled APIs have no promise and no gates | Every API is Alpha, Beta or Stable. An unmarked API is Stable | The same | ADR [0007](adrs/versioning/0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating); [VERSIONING 1.4](../guidelines/VERSIONING.md#14-apis-versioning), [2.5](../guidelines/VERSIONING.md#25-add-a-new-alpha-api-rust-or-rest), [2.6](../guidelines/VERSIONING.md#26-add-a-new-beta-api-rust-or-rest) |
| REST breaking changes | Unlevelled APIs: in any release, with a changelog note. An API the gear marks Alpha, Beta or Stable follows the rules of its level | **Mandatory**: Alpha: any release. Beta: never in place, removed only in a breaking release. Stable: never within a contract major | The same | ADR [0009](adrs/versioning/0009-api-compatibility.md), [0012](adrs/versioning/0012-api-deprecation-removal.md); [VERSIONING 2.4](../guidelines/VERSIONING.md#24-break-a-stable-rest-contract), [2.7](../guidelines/VERSIONING.md#27-change-an-alpha-api-rust-or-rest), [2.8](../guidelines/VERSIONING.md#28-change-or-remove-a-beta-api-rust-or-rest) |
| Deprecation before removal | Optional for unlevelled APIs. A marked API follows the rules of its level | **Mandatory**: Stable: required. Beta: recommended | The same | ADR [0012](adrs/versioning/0012-api-deprecation-removal.md); [VERSIONING 2.4](../guidelines/VERSIONING.md#24-break-a-stable-rest-contract) |
| Rust SDK breaking changes | Cargo's rules: a break takes a breaking version | The same. In an `x.y.z` crate, preferably grouped into a planned major | The same | ADR [0004](adrs/versioning/0004-crate-versions.md), [0006](adrs/versioning/0006-gear-sdk-plugin-compatibility.md); [VERSIONING 2.2](../guidelines/VERSIONING.md#22-add-a-compatible-rust-interface-change), [2.3](../guidelines/VERSIONING.md#23-break-a-rust-interface) |
| Database migrations | At any crate version, may be squashed or reset; say "requires a fresh database". The three-release split and the upgrade floor are optional. A migration still bumps at least the minor (the next snapshot in `0.0.z`) | Forward-only, never edited (a `0.0.z` crate is exempt). Any migration bumps at least the minor. Contract changes take three releases with an upgrade floor | The same, plus a CI job that runs the previous release's tests on the schema migrated by the candidate | ADR [0016](adrs/versioning/0016-db-migration-versioning.md); [VERSIONING 1.7](../guidelines/VERSIONING.md#17-db-migrations), [2.11](../guidelines/VERSIONING.md#211-add-a-database-migration) |
| GTS schemas | The rules of the identifier profile: `v0~` can change shape, `v0.N~` minors are immutable, `v1~` and up is compatible only | The same. A Stable API never refers to a `v0~` schema | The same | ADR [0013](adrs/versioning/0013-gts-maturity.md); [VERSIONING 1.5](../guidelines/VERSIONING.md#15-gts-versioning), [2.10](../guidelines/VERSIONING.md#210-change-a-gts-schema) |
| Support and LTS | No commitment expected | Optional LTS lines, declared in `gear.gdl` | The same | ADR [0014](adrs/versioning/0014-release-line-support.md); [VERSIONING 1.6](../guidelines/VERSIONING.md#16-crates-lifecycle), [2.12](../guidelines/VERSIONING.md#212-ship-a-fix-to-an-older-line) |
| Specifications | A short PRD (p1) and a DESIGN for contracts, data and tenancy. They may lag the code | PRD, DESIGN and the relevant ADRs match the code | The same | - |
| Steering Committee review of specifications and SDK | High level: boundaries, p1 scope, SDK shape | Thorough | The same | - |
| SDK hygiene | SDK shape reviewed | Public types live in the SDK crate, not database entities, Axum types or internal enums. Contracts tolerate unknown fields and enum variants. Extension points use GTS ([DESIGN_REVIEW.md](../guidelines/DESIGN_REVIEW.md) C4, C7, C8) | The same | - |
| Tests | No minimum | Unit, integration and e2e tests; coverage ≥ 80 % | Coverage ≥ 90 %, plus performance and security tests | - |
| Production and operations | No obligations | Limits, timeouts, metrics, alerts and a tested rollback are in place. No known critical or high defect | The same | - |
| Ownership | An owner is named | The owner is in `.github/CODEOWNERS` | The same | - |
| Security and tenant isolation | Full rules, reviewed | Full rules, reviewed | Full rules, reviewed | - |
| Review severity ([DESIGN_REVIEW.md](../guidelines/DESIGN_REVIEW.md#3-severity)) | One level lower, except security and tenant isolation | No adjustment | One level higher for public contracts, persisted data and compatibility | - |

What a developer does for each kind of change, and which version each change takes, is in [guidelines/VERSIONING.md](../guidelines/VERSIONING.md#2-what-to-do-when-you-change-a-crate).

## 4. Transitions

### 4.1 How a gear is promoted

A gear moves **Sandbox → Incubating → Graduated** ([ADR 0002](adrs/versioning/0002-maturity-names.md)):

1. The gear owner opens a pull request that changes the level in `gear.gdl`.
2. The pull request shows that the gear meets the target level: each row of the obligations table (§3) and each item of the checklist below, with evidence or a link to it.
3. The Gears Steering Committee reviews the pull request. Members are listed in [MAINTAINERS.md](../MAINTAINERS.md). Findings are assessed at the target level. The level changes when the Steering Committee approves and the pull request is merged.

A gear is never promoted for its age, its number of releases or its downloads. A version bump alone is not a promotion, and a promotion does not itself change any version. After Sandbox → Incubating an unmarked API is Stable, so its crate needs `≥ 0.1.0`, unless the owner marks that API Alpha or Beta first ([ADR 0005](adrs/versioning/0005-maturity-version-constraints.md); [VERSIONING 2.13](../guidelines/VERSIONING.md#213-promote-the-gear-to-a-new-project-level)).

### 4.2 New gear → Sandbox

- [ ] Create `gear.gdl` with `maturity = "sandbox"`.
- [ ] Name an owner.
- [ ] Keep crates unpublished (`publish = false`) or publish them under any version. `0.0.x` snapshots are recommended, not required ([ADR 0003](adrs/versioning/0003-publication-channel.md), [ADR 0004](adrs/versioning/0004-crate-versions.md), [ADR 0005](adrs/versioning/0005-maturity-version-constraints.md)). A published crate with a Stable API needs `≥ 0.1.0`.
- [ ] Meet the Sandbox column of §3.

### 4.3 Sandbox → Incubating

In the promotion pull request, change the level in the gear's `gear.gdl`:

```text
gear(
    # …
    maturity = "incubating",    # was "sandbox"
    # …
)
```

- [ ] Evidence: documentation (PRD, DESIGN, ADRs) aligned with actual implementation
- [ ] Mark every API that is not ready as Alpha or Beta. After promotion, an unmarked API is Stable ([guidelines/VERSIONING.md, chapter 2.13](../guidelines/VERSIONING.md#213-promote-the-gear-to-a-new-project-level)).
- [ ] Any published crate (`publish = true`) with an API that has no Alpha or Beta marker is at `≥ 0.1.0`: after promotion such an API is Stable. `0.1.0` is the recommended first version.
- [ ] Migrations are final from the promotion: squash or reset them before it if needed, forward-only from then on.
- [ ] GTS schemas that a Stable API uses are registered at `v1~` or higher.
- [ ] Meet the Incubating column of §3.

### 4.4 Incubating → Graduated

In the promotion pull request, change the level in the gear's `gear.gdl`:

```text
gear(
    # …
    maturity = "graduated",     # was "incubating"
    # …
)
```

- [ ] Evidence: the public documentation and documented contracts are enough for a team outside the initial group to adopt the gear without help.
- [ ] Optionally take `1.0.0` as a planned major ([guidelines/VERSIONING.md, chapter 2.3](../guidelines/VERSIONING.md#23-break-a-rust-interface)). It is recommended, not required.
- [ ] Declare any LTS lines in `gear.gdl`, in the same pull request or later ([ADR 0014](adrs/versioning/0014-release-line-support.md)):

  ```text
  support = [
      line(package = "cf-gears-billing-sdk", line = "1", lts = true,
           bugfix_until = "2028-06-30", security_until = "2028-12-31", owner = "Billing maintainers"),
  ],
  ```
- [ ] Meet the Graduated column of §3.

### 4.5 Retirement

A gear does not move down a level. A gear that is no longer developed is retired, which is a lifecycle fact separate from the level ([ADR 0002](adrs/versioning/0002-maturity-names.md)):

- [ ] Record the retirement in `gear.gdl`, keeping the level, and name the replacement and the migration path in the README:

  ```text
  gear(
      # …
      maturity = "graduated",     # unchanged: the last level
      lifecycle = "retired",      # new; the GDL field is not defined yet
      replaced_by = "billing-v2", # the replacing gear
      # …
  )
  ```
- [ ] Deprecate the SDK entry points and REST contracts ([ADR 0012](adrs/versioning/0012-api-deprecation-removal.md)).
- [ ] Keep the promises of the last level until removal, including every supported line declared in `gear.gdl` ([ADR 0014](adrs/versioning/0014-release-line-support.md)).
