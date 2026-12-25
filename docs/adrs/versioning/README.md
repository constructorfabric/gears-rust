# Versioning ADRs

Index of the architecture decisions on project maturity, crate versions, API maturity and releases. All are **proposed**.

The rules a developer follows are in [guidelines/VERSIONING.md](../../../guidelines/VERSIONING.md), and the gear maturity levels in [docs/MATURITY.md](../../MATURITY.md). This page states no rules; each ADR holds its decision, the options considered and the reasons.

## Decisions

| ADR | Decides | Applied in |
|---|---|---|
| [0001](0001-project-maturity-levels.md) | A gear has one of three adoption levels | [VERSIONING §1.1](../../../guidelines/VERSIONING.md#11-maturity), [MATURITY.md](../../MATURITY.md) |
| [0002](0002-maturity-names.md) | The levels use the CNCF names Sandbox, Incubating and Graduated | [VERSIONING §1.1](../../../guidelines/VERSIONING.md#11-maturity), [MATURITY.md](../../MATURITY.md) |
| [0003](0003-publication-channel.md) | Public gear, SDK and plugin crates are published on crates.io | [VERSIONING §1.2](../../../guidelines/VERSIONING.md#12-publishing) |
| [0004](0004-crate-versions.md) | `0.0.x` snapshots, dotted pre-releases and planned majors | [VERSIONING §1.3](../../../guidelines/VERSIONING.md#13-crates-versioning) |
| [0005](0005-maturity-version-constraints.md) | Maturity sets minimum crate versions, never the reverse | [VERSIONING §1.3](../../../guidelines/VERSIONING.md#13-crates-versioning) |
| [0006](0006-gear-sdk-plugin-compatibility.md) | Gear, SDK and plugin crates are versioned independently | [VERSIONING §1.3](../../../guidelines/VERSIONING.md#13-crates-versioning) |
| [0007](0007-api-maturity-levels.md) | Each API contract or operation is Alpha, Beta or Stable | [VERSIONING §1.4](../../../guidelines/VERSIONING.md#14-apis-versioning) |
| [0008](0008-api-version-identifier.md) | The API version identifier is major-only; the level is metadata | [VERSIONING §1.4](../../../guidelines/VERSIONING.md#14-apis-versioning) |
| [0009](0009-api-compatibility.md) | What counts as a breaking API change, checked by oasdiff and cargo-semver-checks | [VERSIONING §1.4](../../../guidelines/VERSIONING.md#14-apis-versioning) |
| [0010](0010-api-maturity-markers.md) | The level is declared once in code; clients see derived markers | [VERSIONING §1.4](../../../guidelines/VERSIONING.md#14-apis-versioning) |
| [0011](0011-api-non-stable-access.md) | Alpha is gated at build time; Alpha and Beta are served only on deployment opt-in | [VERSIONING §1.4](../../../guidelines/VERSIONING.md#14-apis-versioning) |
| [0012](0012-api-deprecation-removal.md) | How deprecation is marked, and when each level can be removed | [VERSIONING §1.4](../../../guidelines/VERSIONING.md#14-apis-versioning) |
| [0013](0013-gts-maturity.md) | A GTS schema's stability profile comes from its GTS major | [VERSIONING §1.5](../../../guidelines/VERSIONING.md#15-gts-versioning) |
| [0014](0014-release-line-support.md) | Support and end dates per release line are declared in `gear.gdl` | [VERSIONING §1.6](../../../guidelines/VERSIONING.md#16-crates-lifecycle) |
| [0015](0015-branching-backports.md) | Maintenance branches are cut only when a supported line needs a fix | [VERSIONING §1.6](../../../guidelines/VERSIONING.md#16-crates-lifecycle) |
| [0016](0016-db-migration-versioning.md) | A database migration bumps at least the minor; its class decides minor or major | [VERSIONING §1.7](../../../guidelines/VERSIONING.md#17-db-migrations) |

## Background research

Not policy. The ADRs cite these as evidence; where they differ from an ADR, the ADR wins.

- [CNCF industry overview](cncf-rust-industry-overview.md): release and API maturity practice in 56 CNCF projects, with a Rust focus.
- [API maturity industry survey](api-maturity-industry-survey.md): how 30 API-centric projects expose Alpha and Beta APIs.
- [CNCF maturity and Cargo guide](cncf-maturity-and-cargo-guide.md): CNCF project maturity and how it maps to an engineering lifecycle and Cargo.
- [Overview deck](gears-release-policy-overview.pptx): the decisions as slides.
