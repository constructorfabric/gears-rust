# Releasing Artifacts: the Build Process per Artifact Class

**Owner:** CI and release maintainers · [Document control and approval](#document-control-and-record)

This companion to [RELEASING.md](RELEASING.md) and [deploy/README.md](../deploy/README.md)
describes what the workflows attempt, where to find the tool versions and how to
check the results. The [dated record](#checking-the-newest-release-of-each-class)
identifies the artifacts checked on 2026-12-29 and the evidence for each.

## Table of Contents

- [Artifact classes](#artifact-classes)
- [The release pipeline](#the-release-pipeline)
- [Crates](#crates)
- [Container images](#container-images)
- [Helm charts](#helm-charts)
- [Checking the newest release of each class](#checking-the-newest-release-of-each-class)
- [Document control and record](#document-control-and-record)
- [Sources](#sources)

## Artifact classes

| Class | Destination | Identity | Release records |
|---|---|---|---|
| Crate | [crates.io](https://crates.io/) | SHA-256 of the published `.crate` | Registry version, per-crate tag when present and [path-dependent release notes](#crates) |
| Container image | `ghcr.io/constructorfabric/<component>` | OCI image index digest | [Image job](../.github/workflows/publish-artifacts.yml) log, build attestations and signature |
| Helm chart | `ghcr.io/constructorfabric/charts/<component>` | OCI manifest digest | [Chart job](../.github/workflows/publish-artifacts.yml) log and signature |

A registry push can succeed before a later step fails. Check the records for the digest or
checksum you consume. A version tag alone does not establish what was built or signed.

## The release pipeline

In the upstream repository, [release-plz.yml](../.github/workflows/release-plz.yml)
runs on pushes to `main` and supports manual selection of `release` or `release-pr`.

1. **Publish crates.** The `release` job checks out the triggering revision, clears local
   Cargo caches, prepares the [build tools](#crates) and invokes `release-plz release`.
   It supplies `CRATES_IO_TOKEN` as the registry token. Pushes to `main` use the
   `ci-trusted` environment. Repository API calls use the release App token when
   available and otherwise fall back to the workflow token.
2. **Collect results.** The job snapshots tags and retries failed attempts after waiting
   and fetching tags. [Collection](../tools/scripts/release_retry.py) combines action
   output with newly observed tags matching workspace packages and manifest versions.
   A later push can retry unpublished versions. After a successful attempt, collection
   can also create a missing tag at the commit recorded in a published archive and
   include it in the results. It reports an unknown commit or a missing Git-only tag as
   an error. It does not recreate a missing GitHub Release. Maintainers may need to
   restore that record manually.
3. **Plan and publish components.** If collection reports releases and the run was
   not cancelled, `plan-publish` can run even after a failed release job.
   [The planner](../tools/scripts/resolve_release.py) matches collected tags to crate
   prefixes in [the component manifest](../deploy/components.yaml). For each match,
   `publish` calls [publish-artifacts.yml](../.github/workflows/publish-artifacts.yml)
   with the component, version and `latest` enabled. A
   [manual dispatch](../deploy/README.md#releasing) can also supply a component
   and version directly. It defaults `latest` to false.

On a push, the separate `release-pr` job waits for `release` to finish and can proceed
after failure unless cancelled. It proposes version bumps and changelog updates.
[Merging that PR](RELEASING.md#how-the-flow-works) normally puts new versions on
`main`. Publication depends on the versions and existing records, not the PR label.

## Crates

**Build and checks.** [Cargo manifests](RELEASING.md#what-gets-published) determine
registry eligibility. For eligible versions absent from crates.io, release-plz works
in [dependency order](RELEASING.md#dependency-ordering). Cargo packages the crate,
normalizes its manifest and builds library and binary targets for verification.
[Publication](RELEASING.md#safety-checks) runs no test suite and does not wait for CI.
Selected unpublishable components use [`git_only`](../release-plz.toml) to participate
in versioning and tagging without a registry upload.

- [Release PR compatibility checks](RELEASING.md#release-pr-blocked-by-the-semver-check)
  use `cargo-semver-checks` by default. Check the workspace setting and per-package
  `semver_check` overrides in [release-plz.toml](../release-plz.toml).
- [CI](../.github/workflows/ci.yml) skips pushes to `main` and eligible PRs that change
  only `**/*.md` or `docs/**`. A skipped commit has no CI result of its own and
  inherits none. Earlier results are relevant only to the extent that the
  [tested code is unchanged](RELEASING.md#safety-checks).
- Check individual job conditions and results for Clippy, dependency policy, tests,
  FIPS and architecture checks. When selected, `repo-checks` runs
  [`make check-release-config`](../tools/scripts/check_release_config.py) for
  publication restrictions, release metadata rules and development dependency cycles.
  [CodeQL](../.github/workflows/codeql.yml) and
  [ClusterFuzzLite](../.github/workflows/clusterfuzzlite.yml) have separate triggers.

**Tools and versions.** Read the [workflow](../.github/workflows/release-plz.yml)
at the run revision for action commits, the Go version range for the FIPS build and
the `protoc` tool input. Rust comes from [rust-toolchain.toml](../rust-toolchain.toml).
For release-plz and `cargo-semver-checks`, open `action.yml` in
[release-plz/action](https://github.com/release-plz/action) at the commit the workflow
pins. Check the install log for the resolved binaries when inputs are ranges or defaults.

**Records and verification.** The [release policy](RELEASING.md#what-gets-a-changelog-and-a-github-release)
and [package settings](../release-plz.toml) target a `<crate>-v<version>` tag for
each published crate. Publishable `gears/**` crates normally have separate
[GitHub Releases](https://github.com/constructorfabric/gears-rust/releases) and
[CHANGELOG.md](../CHANGELOG.md) sections. The `libs/**` framework shares the
`cf-gears-toolkit` entry. See the Release PR for review history and the run log for
publication and recovery. To identify the archive, compare its SHA-256 with the
registry checksum as in the [dated check](#checking-the-newest-release-of-each-class).
Check the source tag separately against the archive’s `.cargo_vcs_info.json` when
available, including any dirty-worktree flag.

## Container images

**Build.** The [resolve job](../.github/workflows/publish-artifacts.yml) reads
[component recipes](../deploy/components.yaml) at the workflow checkout.
[Resolution](../tools/scripts/resolve_release.py) supplies the Dockerfile, build
arguments and checkout ref. For a crate-backed component, the ref is its release tag,
which can point to a different commit from the publishing run. The `image` job runs
only for an image recipe. It checks out the resolved ref, prepares tags, logs in to
GHCR and uses Buildx to push the version tag and, if requested, `latest`.

**Tools and checks.** The [image job](../.github/workflows/publish-artifacts.yml)
pins Docker actions and specifies the target platform, `provenance: mode=max` and
`sbom: true`. Check the run log for the Buildx version. The
[Flight Control](../deploy/docker/flight-control.Dockerfile) and
[gear](../deploy/docker/oop-gear.Dockerfile) recipes specify base digests.
[`make docker-pins`](../tools/scripts/ci.py) in [E2E](../.github/workflows/e2e.yml)
rejects missing digest pins in the checked Dockerfiles and warns on Rust builder
version drift. Check the [CI results](#crates) for the actual source revision.
Neither a passing CI run nor an attestation format is enforced by the image job.

**Records and verification.** The job requests build attestations, signs the pushed
digest with keyless cosign and writes the signed reference to its step summary.
Inspect the [registry](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry)
index and the attestation manifest for the actual predicates. Both image and chart jobs
request `packages: write` for publication and `id-token: write` for signing. Both install
cosign with [cosign-installer](https://github.com/sigstore/cosign-installer). Without a
`cosign-release` input, the version is the default in the installer’s `action.yml` at the
commit the [workflow](../.github/workflows/publish-artifacts.yml) pins. Read the workflow
at the revision of the run being checked.

To require the publishing workflow on `main`, set `ARTIFACT` to the image or chart
repository **with its digest** (`repository@sha256:…`) and run:

```bash
cosign verify "$ARTIFACT" \
  --certificate-identity 'https://github.com/constructorfabric/gears-rust/.github/workflows/publish-artifacts.yml@refs/heads/main' \
  --certificate-oidc-issuer 'https://token.actions.githubusercontent.com'
```

This checks the signer’s workflow ref, which is distinct from the source checkout tag.
An identity pattern that stops before the ref accepts every ref of that workflow. The
exact identity above accepts only `main`.

## Helm charts

**Build.** The [chart job](../.github/workflows/publish-artifacts.yml) requires a
successful resolution, a chart and a run that has not been cancelled. An image job
failure blocks it. A skipped image job is allowed for the chart-only
[`toolkit-platform` umbrella](../deploy/README.md#platform-manual). The umbrella
has no crate tag, so [resolution](../tools/scripts/resolve_release.py) leaves the
checkout ref empty and checkout uses the dispatch revision.

1. Check out the resolved source, install Helm and cosign, and log in to GHCR.
2. [Update dependencies](../tools/scripts/update-helm-deps.sh) for discovered gear
   charts using `toolkit-common`, then for the umbrella.
3. For an image-bearing component, set `image.tag` in the chart values to the release
   version. Package with that version as both chart version and app version.
4. Push to the [Helm OCI registry](https://helm.sh/docs/topics/registries/).
   The job fails if it extracts no digest from the push output. It logs the pushed
   reference, signs the digest and records the signed reference in the step summary.

**Tools and checks.** The [publish workflow](../.github/workflows/publish-artifacts.yml)
and [Helm checks](../.github/workflows/helm.yml) each specify their Helm version
and verify the downloaded archive against their own SHA-256. The publish job uses
runner-provided `yq` and the [cosign installer default](#container-images).
The separate Helm workflow runs on manual dispatch and on PRs to `main` that match its
path filter. It lints discovered charts but renders only the umbrella and Flight Control
configurations. Publishing does not wait for those checks.

**Records and verification.** Use the chart’s own GHCR digest under `charts/<component>`
and the [exact signer check](#container-images). The stamped image tag is a version
reference. Verify the corresponding image digest separately.

## Checking the newest release of each class

### 2026-12-29 — crates

At [the reviewed revision](https://github.com/constructorfabric/gears-rust/tree/7054f408464ae630d0481acc86b784da64a67b7e),
Cargo reported 94 publishable `gears/**` and 36 publishable `libs/**` packages.
All 130 had records in the [crates.io index](https://index.crates.io/config.json).
The check compared the latest `pubtime` across all versions of each name, including yanked
versions, independently of GitHub Releases. All names at this revision use the
four-or-more-character index layout. Run from the workspace root in Bash:

```bash
set -euo pipefail
cargo metadata --no-deps --format-version 1 |
  jq -r '.packages[] | select(.publish != []) | .name' |
  while read -r name; do
    path="${name:0:2}/${name:2:2}/$name"
    curl --retry 3 -fsSL "https://index.crates.io/$path" |
      jq -ser --arg n "$name" '
        if length > 0 and all(.[]; .name==$n and .pubtime!=null)
        then max_by(.pubtime) | [.pubtime,.name,.vers,.cksum,.yanked] | @tsv
        else error($n) end'
  done | LC_ALL=C sort -r
```

The latest `libs/**` publication was
[`cf-gears-toolkit-durable-execution` 0.3.1](https://crates.io/api/v1/crates/cf-gears-toolkit-durable-execution/0.3.1)
at 2026-12-25T01:51:36Z. The newest in `gears/**` **and overall** was
[`cf-gears-vault-credstore-plugin` 0.1.0](https://crates.io/api/v1/crates/cf-gears-vault-credstore-plugin/0.1.0)
at **2026-12-29T16:34:47Z** (index precision), not yanked.
The downloaded archive matched the registry SHA-256
`749ab143de3f9660f8885cd28151928e9568c790fe1caf92447f9860b178731a`.
Its source metadata and [tag](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-vault-credstore-plugin-v0.1.0)
both identify [the commit](https://github.com/constructorfabric/gears-rust/commit/bebb265edc9e1865856b688661287b4a725d4a88)
of [run 52563162970](https://github.com/constructorfabric/gears-rust/actions/runs/52563162970).
The release-plz action pinned at that commit
[defaults to release-plz `0.5.0`](https://github.com/release-plz/action/blob/9e6a522cd311cdbedafbbb111a9aa82d2f97f90b/action.yml).

```bash
n=cf-gears-vault-credstore-plugin
v=0.1.0
archive=$(mktemp)
curl -fsSL "https://static.crates.io/crates/$n/$n-$v.crate" -o "$archive"
shasum -a 256 "$archive"   # compare with the index checksum above
tar -xzOf "$archive" "$n-$v/.cargo_vcs_info.json"
gh api "repos/constructorfabric/gears-rust/commits/$n-v$v" --jq .sha
```

### 2026-12-29 — images and charts

In [GitHub Packages](https://github.com/constructorfabric/gears-rust/packages),
open **View all tagged versions** for each package. Find the newest version
tag by publication time, skipping `latest` and signature tags. Open the version
and hover over its date for the exact time. Compare images and `charts/`
packages separately. Match each digest to the push in the run log, including
manual runs and retries, even if signing failed. The date belongs to the
published digest and cannot tell you when a tag moved.

The newest public versions were both `event-broker` 0.6.1. GitHub Packages
recorded the [image](https://github.com/orgs/constructorfabric/packages/container/event-broker/1840908769?tag=0.6.1)
at 2026-12-25T02:14:37Z and the [chart](https://github.com/orgs/constructorfabric/packages/container/charts%2Fevent-broker/1840912520?tag=0.6.1)
at 2026-12-25T02:15:44Z. Both digests match the logs of
[run 51694465330, attempt 2](https://github.com/constructorfabric/gears-rust/actions/runs/51694465330/attempts/2).

The [source tag](https://github.com/constructorfabric/gears-rust/tree/cf-gears-event-broker-server-v0.6.1)
points to [a089bb948](https://github.com/constructorfabric/gears-rust/commit/a089bb94895b8aa6b73b3d1d5d1f50de957fc147),
distinct from the [workflow revision](https://github.com/constructorfabric/gears-rust/blob/aa17dd18c99d2569fcf7e494a46deb6be9cf2293/.github/workflows/publish-artifacts.yml).
Both digests passed the [exact main-ref signature check](#container-images).
The installer pinned at that workflow revision
[defaults to cosign `v3.1.5`](https://github.com/sigstore/cosign-installer/blob/881c63bd87e38389154debd8331404ce7ca8a3ab/action.yml).

| Artifact | Digest verified |
|---|---|
| `ghcr.io/constructorfabric/event-broker:0.6.1` | `sha256:4d50f27b88b2ae51a371b44005491a5fe465b511207fd544cffcf72ba8753052` |
| `ghcr.io/constructorfabric/charts/event-broker:0.6.1` | `sha256:3bdeb9d7803648d5a8193e5893630640d95cd776ad0286dd752bd0d45c6a1b52` |

The image index listed a `linux/amd64` manifest and an attestation manifest.
The latter’s layer annotations identified [SPDX](https://spdx.dev/) and
[SLSA provenance v1](https://slsa.dev/provenance/v1) predicates. This checks
their presence, not their contents.

```bash
image=ghcr.io/constructorfabric/event-broker
docker buildx imagetools inspect "$image:0.6.1"
docker buildx imagetools inspect ghcr.io/constructorfabric/charts/event-broker:0.6.1
docker buildx imagetools inspect --raw \
  "$image@sha256:c718afa83f814f9dd8a18b048007bfb06e3eabbcea1bda4908476ab26cba1f09" |
  jq '.layers[].annotations'
```

## Document control and record

| Field | Record |
|---|---|
| Document owner | CI and release maintainers |
| Author and maintainer of record | @ainetx |
| First adopted | 2026-12-15 |
| Acknowledgement | Review and approval of the adopting pull request by the CI and release maintainers is the recorded acknowledgement; the merge commit carries its date. |
| Review cadence | Once a quarter, CI and release maintainers review [release workflow changes](../.github/workflows/) since the last review, reconcile the build descriptions and repeat the checks above against the newest release of each class. Publish the quarterly results in a [security report issue](security/SECURITY.md#security-reports) with links to the releases and runs. |
| Between reviews | Follow the [release pipeline](#the-release-pipeline) links to the workflows at the commit of the publishing run. Verify the artifact against its own build records. If evidence for a changed step is missing or predates the change, leave the changed step unverified until a run demonstrates it. |
| Frameworks | [OWASP SAMM, I-SB-A](https://owaspsamm.org/model/implementation/secure-build/stream-a/), Level 1; [NIST SSDF, PO.3.1 / PO.3.3 (p. 16)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16), [PW.6.1 / PW.6.2 (p. 23)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23); [NIST SP 800-53, SA-10 (p. 300)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=300) |

## Sources

For a specific release, use the workflow files and scripts linked above at the run’s
revision, the source tree at the resolved checkout and the logs for that attempt.
Check [Dependabot configuration](../.github/dependabot.yml) for update coverage.
An action pin alone does not establish every tool version installed by that action.

- [Release workflow history](https://github.com/constructorfabric/gears-rust/actions/workflows/release-plz.yml)
- [Image and chart workflow history](https://github.com/constructorfabric/gears-rust/actions/workflows/publish-artifacts.yml)
- [Cargo publishing](https://doc.rust-lang.org/cargo/reference/publishing.html)
- [Cosign signing](https://docs.sigstore.dev/cosign/signing/overview/)
