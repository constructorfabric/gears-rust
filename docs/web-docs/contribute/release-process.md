---
title: Release process
description: Per-crate SemVer, gear and API maturity, database and GTS bump rules, deprecation, and release-plz automation.
sidebar:
  label: Release process
  order: 9
---

Gears uses per-crate Semantic Versioning and automated releases. This applies to all Rust crates and to public contracts (Rust API, REST, gRPC/proto, CLI). This page is a summary. The full policy, with one chapter per kind of change, is [guidelines/VERSIONING.md](https://github.com/constructorfabric/gears-rust/blob/main/guidelines/VERSIONING.md). The policy is proposed, and the tooling it describes as planned is not in place yet.

## SemVer rules

- **PATCH (x.y.Z)** — bugfixes, performance, internal refactors, docs/tests. No public API or behavior change that can break downstream compilation.
- **MINOR (x.Y.z)** — backward-compatible new features and APIs. No breaking changes.
- **MAJOR (X.y.z)** — any breaking change.

**Before 1.0**, Cargo reads versions differently:

- In `0.y.z`, a MINOR bump (`0.(y+1).0`) is breaking and a PATCH bump is not.
- In `0.0.z`, every release is breaking and is its own compatibility line. New gears use `0.0.z` snapshots while their interfaces change often.

**Pre-releases** use only `-alpha.N`, `-beta.N` and `-rc.N`, dotted and numbered, so that Cargo orders them correctly. Grouping breaking changes into a **planned major** is recommended: deprecate between majors, then publish `(x+1).0.0-alpha.N` pre-releases and `(x+1).0.0`.

Gear, SDK and plugin crates are versioned independently. A crate is bumped only when its own contract changes. A published version is never overwritten; a bad release is fixed with a new version and yanked.

## What counts as breaking (Rust)

Existing downstream code may fail to compile or a stable contract is violated — e.g. removing/renaming a `pub` item, changing signatures or generic bounds, changing public struct/enum layout, removing a `pub` field or relied-upon trait impl, adding a trait method without a default, or tightening bounds/visibility. **If in doubt, treat it as breaking.**

## Gear and API maturity

- **Gear maturity:** every gear is **Sandbox**, **Incubating** or **Graduated**. The recommended versions are `0.0.x`, `0.x.y` and `x.y.z` respectively, but a version never implies a level. The levels and how a gear is promoted are in [docs/MATURITY.md](https://github.com/constructorfabric/gears-rust/blob/main/docs/MATURITY.md).
- **API maturity:** each contract major or operation is **Alpha** (no promise), **Beta** (a frozen preview, never changed in place) or **Stable** (never broken in place). In Incubating and Graduated gears an API without a marker is Stable. A crate with a Stable API needs a version of at least `0.1.0`.
- **Access:** Alpha and Beta APIs are off by default. A deployment turns them on in its configuration. Alpha code is also compiled only when the binary is built with the gear's `gears_alpha_api` cfg.

## Public contracts

- **Rust crate API** — governed by the SemVer rules above.
- **REST API** — versioned in the URL by major only (`/v1/…`, `/v2/…`). The maturity level is metadata, not part of the path. Breaking a Stable contract, or changing a Beta one, needs a new contract major. The old major is served for as long as the gear's support entry promises.
- **gRPC / Protobuf** — treat `.proto` as public: never reuse field numbers, don't change field types incompatibly, prefer adding optional fields.
- **CLI** — flags, commands, and output formats are public; breaking changes require MAJOR.

## Database migrations and GTS schemas

- A release that adds any **database migration** bumps at least the MINOR version (the next snapshot in `0.0.z`). A patch never includes a migration. A Contract migration, which the previous release cannot run against, needs a MAJOR (a MINOR in `0.y.z`) and, from Incubating on, an upgrade floor. A Sandbox gear has no upgrade promise and may require a fresh database instead. Every release with migrations has a `Schema:` line in its changelog.
- A compatible **GTS schema** change bumps the crate that registers it: a PATCH in `0.y.z`, a MINOR in `x.y.z`.

## Deprecation

Prefer deprecation over removal, with migration notes. There is no fixed deprecation period: a crate line keeps an API for as long as its support entry supports that line.

- **Alpha:** may be removed in any release.
- **Beta:** removed only in a breaking release of the crate.
- **Stable:** deprecate first, then remove the whole major in a breaking release once its replacement is Stable.

## Support and backports

A gear declares its supported release lines, and which of them are LTS, in its `gear.gdl` on `main`. Only LTS lines carry a commitment. Fixes land on `main` first. A maintenance branch is cut from the release commit only when an LTS line needs a fix, and a backport is always a patch.

## Automation (release-plz)

- Release PRs are labeled `release-plz`.
- The repository-level `CHANGELOG.md` is the single changelog source.
- ToolKit is released as a unified framework: only `cf-gears-toolkit` produces changelog entries and releases; other `cf-gears-toolkit-*` crates publish without separate entries.
- A planned `cargo gears` check will enforce the bump rules above on top of release-plz and cargo-semver-checks. It may raise a bump, never lower it. Until then, reviewers check them.

The maintainer steps are in [docs/RELEASING.md](https://github.com/constructorfabric/gears-rust/blob/main/docs/RELEASING.md).

## Required release notes

Every release documents **Added**, **Changed**, **Fixed**, and **Breaking** (with migration steps). If you touched a public surface, justify the version-bump category in the PR description.

## See also

- [Code contribution guide](../code-contribution-guide/) — the PR workflow that precedes a release.
- [guidelines/VERSIONING.md](https://github.com/constructorfabric/gears-rust/blob/main/guidelines/VERSIONING.md) — the full versioning policy: what to do for each kind of change and how to check it.
- [docs/MATURITY.md](https://github.com/constructorfabric/gears-rust/blob/main/docs/MATURITY.md) — gear maturity levels and promotion.
- [CONTRIBUTING.md](https://github.com/constructorfabric/gears-rust/blob/main/CONTRIBUTING.md) — the versioning section for contributors.
