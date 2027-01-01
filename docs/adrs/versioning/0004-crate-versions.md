---
description: "For Gears: use Cargo versions for compatibility and named release candidates."
status: proposed
date: 2026-12-11
---

# Use Cargo versions for compatibility and named release candidates


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [How SemVer and Cargo read these versions](#how-semver-and-cargo-read-these-versions)
  - [What "permanent" means for 0.0.x](#what-permanent-means-for-00x)
  - [How the options behave in one dependency graph](#how-the-options-behave-in-one-dependency-graph)
  - [Pre-release form](#pre-release-form)
  - [Grouping breaking changes into a planned major](#grouping-breaking-changes-into-a-planned-major)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Exploratory 0.0.x snapshots](#a-exploratory-00x-snapshots)
  - [B. Start with 0.1.0-alpha.1](#b-start-with-010-alpha1)
  - [C. Start with 0.1.0](#c-start-with-010)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-crate-versions`

## Context and Problem Statement

An early crate can change every week before maintainers have selected a first release target. Which version lets consumers tell exploration from testing a named release?

The version is more than a label. Cargo reads it to decide which updates a requirement accepts, which versions can share one build, and which versions stay hidden unless a consumer asks for them. The choice of the first version therefore decides what the maintainers can change without surprising a consumer, and what a consumer can do without editing a manifest.

## Decision Drivers

- Allow breaking snapshots without an automatic update for full version requirements.
- Make testing a named target an explicit choice.
- Promise only the compatibility the team can keep today.
- Let independently developed libraries that use the same early crate build together.

## Considered Options

* **A. Exploratory 0.0.x snapshots**
* **B. Start with 0.1.0-alpha.1**
* **C. Start with 0.1.0**

## Decision Outcome

Chosen option: "A. Exploratory 0.0.x snapshots", because Cargo already gives `0.0.z` the meaning the team needs: every release is its own compatibility line. A crate whose API can change weekly gets a version that says so, a full requirement stays on the snapshot a consumer tested, and no first release target has to be named yet. Snapshots also allow independent adoption before maintainers choose a release target.

Start an exploratory crate at `0.0.1` when each snapshot can change its public API. Start at `0.1.0-alpha.1` when testing a specific first release with consumers is already the goal. Start at `0.1.0` when the team can already keep compatible patches within that minor line. The choice belongs to the crate. A project can graduate independently.

```text
Can the team keep patch releases compatible within a minor line today?
  |
  +-- yes --> C. 0.1.0
  |
  +-- no  --> Is there a named first release that consumers should test now?
                |
                +-- yes --> B. 0.1.0-alpha.1
                |
                +-- no  --> A. 0.0.1
```

| Starting point | What consumers get | Cost |
|---|---|---|
| `0.0.x` | Regular releases. A full requirement such as `"0.0.1"` selects that patch. | Even a fix needs a manifest edit. Broader requirements such as `"0.0"` can pick up later snapshots. |
| `0.1.0-alpha.N` | Ordinary requirements exclude alphas. An opted-in `"0.1.0-alpha.1"` can select alpha.2, beta, RC, final or a later compatible regular release. | A breaking alpha can arrive on update. Exact pins avoid this, but two different exact pins for the same target and source conflict. |
| `0.1.0` immediately | Consumers can take compatible patches. | Each breaking change needs a new minor. Choose this when the team can already keep that promise. |

Moving from one starting point to another is always a step up in version order, so no choice closes a later one:

```text
0.0.9  <  0.1.0-alpha.1  <  0.1.0-beta.1  <  0.1.0-rc.1  <  0.1.0  <  1.0.0
```

### How SemVer and Cargo read these versions

SemVer 2.0.0 and Cargo agree on `x.y.z` from `1.0.0` and differ below it.

- **SemVer** treats every `0.y.z` as initial development where anything may change. It does not separate `0.0.z` from `0.y.z`. It orders a pre-release such as `-alpha.1` before its normal version and warns that it may not satisfy the compatibility of that version.
- **Cargo** adds a convention. Two versions are compatible when their left-most non-zero number is the same. A pre-release is not selected unless the requirement asks for one.

| Form | Cargo's compatibility line | Default requirement means | A breaking change bumps | What it says to a consumer |
|---|---|---|---|---|
| `0.0.z` | Each version alone | `"0.0.3"` is `>=0.0.3, <0.0.4`. `"0.0"` is `>=0.0.0, <0.1.0`. | `z`, on every release | Nothing is promised between releases. |
| `0.y.z`, `y` of 1 or more | The minor line `0.y` | `"0.2.3"` is `>=0.2.3, <0.3.0` | `y` | Patches within `0.y` are compatible. A new minor can break. |
| `x.y.z`, `x` of 1 or more | The major line `x` | `"1.2.3"` is `>=1.2.3, <2.0.0` | `x` | Minor releases add. Patches fix. A new major can break. |

```text
Each bracket is one Cargo compatibility line. Versions in a bracket can replace each other.

0.0.z   [0.0.1] [0.0.2] [0.0.3] ...
0.y.z   [0.1.0  0.1.1  0.1.2] [0.2.0  0.2.1] ...
x.y.z   [1.0.0  1.0.1  1.1.0  1.2.0] [2.0.0  2.1.0] ...
```

| Step | Compatible under Cargo | Compatible under SemVer |
|---|---|---|
| `0.0.1` to `0.0.2` | No | No promise. Initial development, anything may change. |
| `0.1.0` to `0.1.1` | Yes | No promise. Initial development, anything may change. |
| `0.1.0` to `0.2.0` | No | No promise. Initial development, anything may change. |
| `1.0.0` to `1.0.1` | Yes | Yes. Backward-compatible bug fixes only. |
| `1.0.0` to `1.1.0` | Yes | Yes. Backward-compatible additions. |
| `1.0.0` to `2.0.0` | No | No. Incompatible API changes. |

The two columns differ only below `1.0.0`. Cargo's column says which updates a requirement accepts. SemVer's column says what the maintainers promised. For `0.1.0` to `0.1.1` Cargo accepts the update while SemVer promises nothing, so the promise comes from the maintainers' own policy.

The difference between `0.x.0` and `x.0.0` is the number that carries the break. In a `0.x.0` crate the minor is that number, so `0.3.0` to `0.4.0` can break and `0.3.0` to `0.3.7` should not. In an `x.0.0` crate the major is that number, and a minor release only adds. Cargo enforces neither promise. Maintainers keep it, and tools such as `cargo-semver-checks` find many Rust API breaks. If the changed code adds any database migration, the release bumps at least the minor version. In `0.0.z`, where every release is its own line, it takes the next snapshot. A patch of a `0.y.z` or `x.y.z` crate never includes a migration. ([ADR 0016](0016-db-migration-versioning.md))

**Pre-releases.** `alpha`, `beta` and `rc` are not compatibility lines. They are a suffix on a target version, such as `0.1.0-alpha.1`. Cargo gives the three words no special meaning. It only orders them: dot-separated parts compare left to right, numbers numerically and words alphabetically, and any pre-release sorts before its final version. What each word promises for Gears is defined in [Consequences](#consequences).

```text
0.1.0-alpha.9 < 0.1.0-alpha.10 < 0.1.0-beta.1 < 0.1.0-rc.1 < 0.1.0 < 0.1.1
\____________ pre-releases ______________________________/   \_ regular _/
Requirement "0.1.0":          selects only the regular releases.
Requirement "0.1.0-alpha.1":  selects every version in this list.
```

Which versions each requirement selects, checked against the `semver` crate that Cargo uses:

| Requirement | Selects | Does not select |
|---|---|---|
| `"0.0.1"` | `0.0.1` | `0.0.2`, any `0.1.0` pre-release |
| `"0.0"` | `0.0.1`, `0.0.2` | `0.1.0`, any pre-release |
| `"0.1.0"` | `0.1.0`, `0.1.5` | `0.1.0-alpha.2`, `0.2.0` |
| `"0.1.0-alpha.1"` | `alpha.2`, `beta.1`, `rc.1`, `0.1.0`, `0.1.5` | `0.2.0-alpha.1`, `0.2.0` |
| `"=0.1.0-alpha.1"` | `0.1.0-alpha.1` only | everything else |

So a `0.0.z` snapshot and a `0.1.0-alpha.N` differ in two ways. The snapshot is a regular release that no requirement hides, but a full requirement selects exactly one of them. The alpha is hidden from ordinary requirements, but a requirement that names it floats forward to every later alpha, beta, RC and compatible regular release.

### What "permanent" means for 0.0.x

The Cargo Book recommends: `0.0.x` versions can be used for packages that are permanently unstable. That sentence describes a permitted use. It does not say `0.0.x` can only be used for such packages, and it does not say a package that starts at `0.0.x` must stay there. Cargo cares about compatibility between versions, not about the maintainers' long-term plans.

This ADR reads the recommendation as follows. The wording below is a proposal for Gears, not a quote from Cargo:

> `0.0.x` versions can be used for packages that do not promise compatibility between releases.

Two things are permanent, and one is not:

- **Permanent while the crate stays in `0.0.z`:** no release is compatible with another. There is no patch or minor inside `0.0.z`, so no later `0.0.z` can offer compatibility. Offering it means leaving the series.
- **Not permanent for the crate:** nothing in Cargo or crates.io marks a crate as permanently `0.0.z`. The version states the current contract, not a commitment about the whole future of the crate.

Cargo accepts any step up in version order, so a `0.0.z` crate can mature in several ways. The crate name `foo-sdk` below is an example.

```text
Stay            0.0.1 -> 0.0.2 -> ... -> 0.0.40
                Valid. Each release is its own line, with no promise.

Become 0.y      0.0.7 -> 0.1.0 -> 0.1.1 -> 0.2.0
                Valid. From 0.1.0 the minor is the break number and
                0.1.0 -> 0.1.1 is compatible.

Become 1.x      0.0.7 -> 1.0.0 -> 1.0.1 -> 2.0.0
                Valid. 0.y can be skipped. The major is the break number.

Go back         0.1.0 -> 0.0.8
                Cargo accepts it, but it breaks the upward order readers expect.
```

Fixes for an older line come from a maintenance branch, as [ADR 0015](0015-branching-backports.md) describes.

A consumer who requires `"0.0.7"` stays on `0.0.7` after `0.1.0` and `1.0.0` appear. A consumer who requires `"0.0"` also stays below `0.1.0`. Graduation never reaches a consumer by accident. The consumer edits the manifest and adopts the new line on purpose, which is the same property that makes snapshots safe to publish.

Gears uses `0.0.z` as a phase, not as a permanent label. A crate that expects to offer compatibility later still starts there while it cannot keep that promise.

```text
Exploration            Maturing API                Stable API
0.0.1 -> 0.0.2 -> ...  0.1.0 -> 0.1.1 -> 0.2.0     1.0.0 -> 1.0.1 -> 1.1.0 -> 2.0.0
break = any release    break = new minor           break = new major
consumer pins one      consumer takes patches      consumer takes minor and patch
```

An existing `0.6.x` crate follows the same rule one level up. It can test its next breaking line as `0.7.0-alpha.1`.

### How the options behave in one dependency graph

Take two independently developed libraries, A and B, that use different releases of the same SDK. Cargo unifies versions inside one compatibility line from one source and errors if the requirements cannot be met by one version. It allows several versions from different compatibility lines. It decides this from version numbers alone, whether or not the SDK actually broke anything.

```text
A. 0.0.z snapshots                 B. Exact alpha pins
Application                        Application
 +-- Library A -> SDK 0.0.1         +-- Library A -> SDK =0.1.0-alpha.1
 +-- Library B -> SDK 0.0.2         +-- Library B -> SDK =0.1.0-alpha.2
Resolves. Two SDK copies,          Fails. One compatibility line,
one per line.                      two exact pins.

B'. Open alpha requirements        C. 0.1.0 line
 +-- Library A -> SDK 0.1.0-alpha.1   +-- Library A -> SDK 0.1.0
 +-- Library B -> SDK 0.1.0-alpha.2   +-- Library B -> SDK 0.1.1
Resolves. One copy, the newest     Resolves. One copy, 0.1.1 or later.
alpha. It can include a break.
```

These results come from a Cargo resolution against a local registry. An exact pin together with a requirement whose floor lies above it also fails, and a pair of full `0.0.z` requirements resolves whether they are exact (`=0.0.1`) or default (`0.0.1`).

Option A composes because Cargo sees two separate lines. That has a cost. The two SDK copies have different Rust type identities, so a type or trait from one copy does not satisfy a lookup for the other. [ADR 0006](0006-gear-sdk-plugin-compatibility.md) covers that hazard. Option B' composes but gives up the control that made an alpha attractive. Option B fails to compose even when alpha.2 changed nothing that library A uses.

### Pre-release form

Write every pre-release as `-<stage>.<number>` with a dot and a number starting at 1. Use only the stages `alpha`, `beta` and `rc`, all lower case: `1.2.0-alpha.1`, `1.2.0-beta.2`, `1.2.0-rc.10`.

SemVer compares a dot-separated numeric part as a number and anything else as text. Only the dotted form keeps release candidates in order past 9:

```text
Dotted:     1.2.0-rc.9  < 1.2.0-rc.10         correct
Undotted:   1.2.0-rc10  < 1.2.0-rc9           wrong, compared as text
No number:  1.2.0-rc    < 1.2.0-rc.1          a bare stage sorts first, so a later "rc" cannot follow "rc.1"
Case:       1.2.0-RC.1  < 1.2.0-alpha.1       upper case sorts before lower case in ASCII
```

CNCF projects mix these forms, sometimes within one project. Examples include `-rc1` next to `-rc.1` (Kubewarden, bpfman), `-alpha` with no number (TiKV, Curvine), `-RC.N` (NATS) and `.rc` (Fluentd). See the [CNCF industry overview](cncf-rust-industry-overview.md). Kubernetes, containerd, Helm, Istio and Crossplane use the dotted form. Gears adopts it as the only accepted form.

The release workflow rejects any other pre-release form before publishing. Starting points are unchanged: exploratory crates still start at `0.0.1`, and the dotted form applies whenever a crate publishes a pre-release.

### Grouping breaking changes into a planned major

Grouping breaking changes into a planned major is recommended, instead of one major per break. A gear that ships a major for every break ends up at `200.x`. GitLab removes deprecated features only in its majors, and Prometheus collected its breaks into `3.0` after a long `2.x` line.

Between majors, every change lands compatibly, and release-plz runs as usual:

| Change | Compatible step between majors | Breaking step, held for the planned major |
|---|---|---|
| Rust SDK item | Add the new item, mark the old one `#[deprecated]` | Remove the deprecated item |
| Beta API | Add the replacement as Alpha ([ADR 0007](0007-api-maturity-levels.md)) | Remove the Beta item |
| Database schema | Expand, then stop using the old shape ([ADR 0016](0016-db-migration-versioning.md)) | Contract migration |

Each deprecation links to the gear's tracking issue for the next major, so the removals are known before the window opens.

A major window for one crate:

```text
1. Open      Fixes for the current line follow ADR 0015: an LTS line gets
             release/<gear>-<x>.x (release/<gear>-0.<y>.x for a 0.y line) from its last tag when a fix is needed.
             On main, run `release-plz set-version <crate>@(x+1).0.0-alpha.1`.
             release-plz and its pre-publish checks stay on; other crates keep
             releasing.
2. Collect   Merge the held breaking changes. release-plz publishes the next
             -alpha.N, or -beta.N / -rc.N after another set-version. A
             pre-release is hidden from existing "x.y" requirements.
3. Close     Run `release-plz set-version <crate>@(x+1).0.0` and let release-plz
             publish it. The previous line keeps the support its table row
             promises (ADR 0014).
```

A window is open while the crate's version on `main` is a pre-release of a new major. The gear owner decides when it opens and keeps it short, because `main` publishes no regular release of that crate while it is open. A major outside a window is still allowed. `cargo gears` warns about it, so that it is a deliberate choice.

The window applies to `x.y.z` crates. In a `0.y.z` crate a new minor is already the breaking number, and a migration alone takes one ([ADR 0016](0016-db-migration-versioning.md#version-bump-per-class)), so grouping there is optional.

### Consequences

For any target, **alpha** invites early testing, **beta** means the planned scope is set, and **RC** is a build the team intends to ship if testing finds no blocker. Stages are optional. Maintainers explicitly select the target and change the label. An application lockfile records its selected versions. Shared SDKs also need [integration checks](0006-gear-sdk-plugin-compatibility.md).

Breaking changes should wait for a planned major. `cargo gears` must warn about a major bump of an `x.y.z` crate that has no open major window ([planned work](../../../guidelines/VERSIONING.md#42-cargo-gears)).

### Confirmation

Check that every published pre-release matches `^\d+\.\d+\.\d+-(alpha|beta|rc)\.[1-9]\d*$`. Resolve a consumer with a full snapshot requirement and another with a prerelease requirement. Check the selected versions against the requirement table. Resolve two libraries that use different `0.0.z` snapshots, then two that use different exact alpha pins, and check that the first resolves and the second fails. Before each promotion, such as `0.0.z` to `0.1.0`, check that a consumer on `"0.0.z"` stays on its snapshot.

The behaviour in this ADR was checked with Cargo 1.98.1 and `semver` 1.0.28 on 2026-12-11.

## Pros and Cons of the Options

### A. Exploratory 0.0.x snapshots

* Good, because each full requirement stays on one snapshot while the team explores the API.
* Good, because the version tells the truth: Cargo already treats every `0.0.z` release as incompatible with the others.
* Good, because the team does not have to name a first release target before it knows it.
* Good, because libraries can privately use different snapshots of the same crate while they migrate at their own pace.
* Good, because graduation to `0.1.0`, an alpha or `1.0.0` is a normal step up, and consumers adopt it on purpose.
* Bad, because consumers must edit manifests even to take a fix.
* Bad, because a snapshot is a regular release, so its version gives Cargo no prerelease filter. Two snapshots can also create distinct Rust type identities in one dependency graph.
* Bad, because readers can mistake `0.0.x` for a permanent label unless the README says whether the crate expects to offer compatibility later.

### B. Start with 0.1.0-alpha.1

* Good, because Cargo and release tools recognize the target as a prerelease.
* Good, because an ordinary dependency requirement excludes the alpha, reducing accidental adoption.
* Good, because alpha, beta and RC give a visible path to a named first release.
* Bad, because different exact alpha pins can prevent two consumers from composing.
* Bad, because a non-exact alpha requirement can pick up a breaking alpha or move to the regular release when Cargo resolves dependencies again.
* Bad, because it commits the crate to a named target before the team knows that target.

### C. Start with 0.1.0

* Good, because compatible fixes can reach consumers through ordinary updates.
* Good, because dependents have a straightforward compatibility line once the team knows the public API it can support.
* Bad, because frequent API breaks require a new minor each time.
* Bad, because shipping regular releases too early puts pressure on the team to preserve an API that is still changing.

## More Information

[Cargo requirements](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#pre-releases) · [Cargo default requirements](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#default-requirements) · [Cargo resolver recommendations](https://doc.rust-lang.org/cargo/reference/resolver.html#recommendations) · [Cargo SemVer compatibility](https://doc.rust-lang.org/cargo/reference/semver.html) · [SemVer](https://semver.org/)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [maturity version constraints](0005-maturity-version-constraints.md), [gear sdk plugin compatibility](0006-gear-sdk-plugin-compatibility.md).
